//! Publish a native session reference only after verifying the writer and
//! matching its PID to Herdr's own foreground job. Herdr owns agent status.
use super::peer;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use socket2::{Domain, SockAddr, Socket, Type};
use std::{
    ffi::OsStr,
    fs,
    io::{BufRead, BufReader, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{FileTypeExt, MetadataExt},
        net::UnixStream,
    },
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

fn call(path: &Path, method: &str, params: Value) -> Result<Value> {
    let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
    // A full listen queue must not block the rest of a batch.
    socket.set_nonblocking(true)?;
    socket.connect(&SockAddr::unix(path)?)?;
    socket.set_nonblocking(false)?;
    let mut stream: UnixStream = socket.into();
    peer(&stream)?;
    let timeout = Some(Duration::from_millis(350));
    stream.set_write_timeout(timeout)?;
    stream.set_read_timeout(timeout)?;
    let request = json!({"id": "xswap", "method": method, "params": params});
    let mut bytes = serde_json::to_vec(&request)?;
    bytes.push(b'\n');
    stream.write_all(&bytes)?;
    let mut bytes = Vec::new();
    BufReader::new(stream.take(128 * 1024)).read_until(b'\n', &mut bytes)?;
    let mut reply: Value = serde_json::from_slice(&bytes)?;
    ensure!(
        reply["id"] == "xswap" && reply["result"].is_object(),
        "Herdr rejected {method}"
    );
    Ok(reply["result"].take())
}

pub(super) fn link(env: &[u8], pane: &[u8], pid: u32, uuid: &str) -> Result<()> {
    let path = env
        .split(|b| *b == 0)
        .find_map(|v| v.strip_prefix(b"HERDR_SOCKET_PATH="))
        .filter(|s| !s.is_empty())
        .context("missing Herdr socket")?;
    let path = Path::new(OsStr::from_bytes(path));
    ensure!(path.is_absolute(), "relative Herdr socket");
    let meta = fs::symlink_metadata(path).context("locate original Herdr socket")?;
    ensure!(
        meta.file_type().is_socket() && meta.uid() == unsafe { libc::geteuid() },
        "unrecognized Herdr socket"
    );
    let pane = std::str::from_utf8(pane)?;
    let target = json!({"pane_id":pane});
    let processes = call(path, "pane.process_info", target.clone())?;
    let job = &processes["process_info"];
    ensure!(
        job["pane_id"] == pane
            && job["foreground_processes"]
                .as_array()
                .is_some_and(|ps| ps.iter().any(|p| p["pid"] == pid)),
        "Herdr did not confirm the resumed foreground PID"
    );
    // This is Herdr's documented Codex session-only message. Do not report
    // lifecycle state, register a new agent or override the resume command.
    let seq = u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos())?;
    call(
        path,
        "pane.report_agent_session",
        json!({
            "pane_id":pane, "source":"herdr:codex", "agent":"codex",
            "agent_session_id":uuid, "session_start_source":"resume", "seq":seq,
        }),
    )?;
    let current = call(path, "pane.get", target)?;
    let session = &current["pane"]["agent_session"];
    ensure!(
        session["agent"] == "codex" && session["value"] == uuid,
        "Herdr has not confirmed the Codex session ID"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    #[ignore = "requires a local Unix socket"]
    fn a_different_foreground_pid_never_receives_the_uuid() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let socket = dir.path().join("herdr.sock");
        let listener = UnixListener::bind(&socket)?;
        let env = format!("HERDR_SOCKET_PATH={}\0", socket.display());
        let worker = std::thread::spawn(move || {
            let (mut client, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&client).read_line(&mut line).unwrap();
            let query: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(query["method"], "pane.process_info");
            assert_eq!(query["params"], json!({"pane_id":"w1:p1"}));
            let reply = json!({"id":"xswap","result":{"process_info":{
                "pane_id":"w1:p1","foreground_processes":[{"pid":99}]
            }}});
            writeln!(client, "{reply}").unwrap();
            listener
        });
        let err = link(env.as_bytes(), b"w1:p1", 42, "private-session").unwrap_err();
        assert!(err.to_string().contains("foreground PID"));
        let listener = worker.join().unwrap();
        listener.set_nonblocking(true)?;
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        Ok(())
    }
}
