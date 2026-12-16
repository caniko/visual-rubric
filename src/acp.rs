#![cfg(feature = "acp")]

use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead as _, BufReader, Read as _, Write as _};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::PoolError;

pub(crate) const DEFAULT_ACP_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_STDERR_BYTES: usize = 64 * 1024;
const EOF_REAP_GRACE: Duration = Duration::from_millis(50);
const EOF_REAP_POLL: Duration = Duration::from_millis(5);
const THREAD_JOIN_GRACE: Duration = Duration::from_secs(1);

type StdinWriteRequest = (Vec<u8>, mpsc::SyncSender<io::Result<()>>);

#[derive(Default)]
struct StderrBuffer {
    bytes: VecDeque<u8>,
    truncated: bool,
}

impl StderrBuffer {
    fn push(&mut self, chunk: &[u8]) {
        if chunk.len() >= MAX_STDERR_BYTES {
            self.bytes.clear();
            self.bytes.extend(&chunk[chunk.len() - MAX_STDERR_BYTES..]);
            self.truncated = true;
            return;
        }
        let overflow = self
            .bytes
            .len()
            .saturating_add(chunk.len())
            .saturating_sub(MAX_STDERR_BYTES);
        if overflow > 0 {
            self.bytes.drain(..overflow);
            self.truncated = true;
        }
        self.bytes.extend(chunk);
    }

    fn to_lossy_string(&self) -> String {
        let mut bytes: Vec<u8> = self.bytes.iter().copied().collect();
        if self.truncated {
            let first_start = bytes
                .iter()
                .position(|b| (b & 0b1100_0000) != 0b1000_0000)
                .unwrap_or(bytes.len());
            bytes.drain(..first_start);
        }
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

pub(crate) struct AcpClient {
    child: Child,
    reaped: bool,
    timeout: Duration,
    worker_id: usize,
    stdin_tx: Option<mpsc::SyncSender<StdinWriteRequest>>,
    stdin_done_rx: Option<mpsc::Receiver<()>>,
    stdin_thread: Option<JoinHandle<()>>,
    stdout_rx: Option<mpsc::Receiver<io::Result<Option<String>>>>,
    stdout_done_rx: Option<mpsc::Receiver<()>>,
    stdout_thread: Option<JoinHandle<()>>,
    stderr_buf: Arc<Mutex<StderrBuffer>>,
    stderr_done_rx: Option<mpsc::Receiver<()>>,
    stderr_thread: Option<JoinHandle<()>>,
    next_id: i64,
    session_id: Option<String>,
}

impl AcpClient {
    pub(crate) fn spawn(
        binary: &Path,
        args: &[String],
        extra_env: &[(OsString, OsString)],
        cwd: Option<&Path>,
    ) -> Result<Self, PoolError> {
        Self::spawn_with_timeout(
            binary,
            args,
            extra_env,
            cwd,
            DEFAULT_ACP_TIMEOUT,
            usize::MAX,
        )
    }

    pub(crate) fn spawn_with_timeout(
        binary: &Path,
        args: &[String],
        extra_env: &[(OsString, OsString)],
        cwd: Option<&Path>,
        timeout: Duration,
        worker_id: usize,
    ) -> Result<Self, PoolError> {
        let mut command = Command::new(binary);
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        for (key, value) in extra_env {
            command.env::<&OsStr, &OsStr>(key.as_os_str(), value.as_os_str());
        }
        let mut child = command
            .spawn()
            .map_err(|e| PoolError::Spawn(format!("spawn {}: {e}", binary.display())))?;

        let Some(mut stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(PoolError::Spawn("acp stdin unavailable".to_string()));
        };
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(PoolError::Spawn("acp stdout unavailable".to_string()));
        };
        let Some(mut stderr) = child.stderr.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(PoolError::Spawn("acp stderr unavailable".to_string()));
        };

        let stderr_buf = Arc::new(Mutex::new(StderrBuffer::default()));
        let stderr_buf_writer = Arc::clone(&stderr_buf);
        let (stderr_done_tx, stderr_done_rx) = mpsc::sync_channel(1);
        let stderr_thread = match thread::Builder::new()
            .name("acp-stderr-drain".to_string())
            .spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    match stderr.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if let Ok(mut guard) = stderr_buf_writer.lock() {
                                guard.push(&buf[..n]);
                            }
                        }
                    }
                }
                let _ = stderr_done_tx.send(());
            }) {
            Ok(handle) => handle,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(PoolError::Spawn(format!(
                    "spawn acp stderr drain thread: {e}"
                )));
            }
        };

        let (stdin_tx, stdin_rx) = mpsc::sync_channel::<StdinWriteRequest>(1);
        let (stdin_done_tx, stdin_done_rx) = mpsc::sync_channel(1);
        let stdin_thread = match thread::Builder::new()
            .name("acp-stdin-writer".to_string())
            .spawn(move || {
                while let Ok((payload, reply)) = stdin_rx.recv() {
                    let result = stdin.write_all(&payload).and_then(|()| stdin.flush());
                    let is_err = result.is_err();
                    let _ = reply.send(result);
                    if is_err {
                        break;
                    }
                }
                drop(stdin);
                let _ = stdin_done_tx.send(());
            }) {
            Ok(handle) => handle,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stderr_thread.join();
                return Err(PoolError::Spawn(format!(
                    "spawn acp stdin writer thread: {e}"
                )));
            }
        };

        let (stdout_tx, stdout_rx) = mpsc::channel();
        let (stdout_done_tx, stdout_done_rx) = mpsc::sync_channel(1);
        let stdout_thread = match thread::Builder::new()
            .name("acp-stdout-reader".to_string())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                loop {
                    let mut line = String::new();
                    match reader.read_line(&mut line) {
                        Ok(0) => {
                            let _ = stdout_tx.send(Ok(None));
                            break;
                        }
                        Ok(_) => {
                            if stdout_tx.send(Ok(Some(line))).is_err() {
                                break;
                            }
                        }
                        Err(err) => {
                            let _ = stdout_tx.send(Err(err));
                            break;
                        }
                    }
                }
                let _ = stdout_done_tx.send(());
            }) {
            Ok(handle) => handle,
            Err(e) => {
                drop(stdin_tx);
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdin_thread.join();
                let _ = stderr_thread.join();
                return Err(PoolError::Spawn(format!(
                    "spawn acp stdout reader thread: {e}"
                )));
            }
        };

        Ok(Self {
            child,
            reaped: false,
            timeout,
            worker_id,
            stdin_tx: Some(stdin_tx),
            stdin_done_rx: Some(stdin_done_rx),
            stdin_thread: Some(stdin_thread),
            stdout_rx: Some(stdout_rx),
            stdout_done_rx: Some(stdout_done_rx),
            stdout_thread: Some(stdout_thread),
            stderr_buf,
            stderr_done_rx: Some(stderr_done_rx),
            stderr_thread: Some(stderr_thread),
            next_id: 1,
            session_id: None,
        })
    }

    pub(crate) fn start_session(
        &mut self,
        cwd: Option<&Path>,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<(), PoolError> {
        let timeout = self.timeout;
        let deadline = Instant::now()
            .checked_add(timeout)
            .unwrap_or_else(Instant::now);
        self.start_session_until(cwd, model, effort, deadline, timeout)
    }

    pub(crate) fn start_session_until(
        &mut self,
        cwd: Option<&Path>,
        model: Option<&str>,
        effort: Option<&str>,
        deadline: Instant,
        timeout: Duration,
    ) -> Result<(), PoolError> {
        let init_id = self.claim_id();
        self.request_until(
            init_id,
            "initialize",
            serde_json::json!({
                "protocolVersion": 1,
                "clientCapabilities": {},
                "clientInfo": {
                    "name": "cb-rubric",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
            deadline,
            timeout,
        )?;

        let cwd = match cwd {
            Some(cwd) => cwd.to_path_buf(),
            None => {
                std::env::current_dir().map_err(|e| PoolError::Rpc(format!("current dir: {e}")))?
            }
        }
        .to_string_lossy()
        .into_owned();
        let session_request_id = self.claim_id();
        let response = self.request_until(
            session_request_id,
            "session/new",
            serde_json::json!({
                "cwd": cwd,
                "mcpServers": []
            }),
            deadline,
            timeout,
        )?;
        let session_id = response["sessionId"]
            .as_str()
            .ok_or_else(|| {
                PoolError::Rpc(format!(
                    "session/new response missing string sessionId: {response}"
                ))
            })?
            .to_string();
        self.apply_session_options(response, &session_id, model, effort, deadline, timeout)?;
        self.session_id = Some(session_id);
        Ok(())
    }

    fn apply_session_options(
        &mut self,
        mut response: serde_json::Value,
        session_id: &str,
        model: Option<&str>,
        effort: Option<&str>,
        deadline: Instant,
        timeout: Duration,
    ) -> Result<(), PoolError> {
        let mut options = response["configOptions"].take();

        // ponytail: an unoffered value only warns, so library defaults such as
        // `gpt-5.5` never break an agent that lacks them; the run then uses the
        // agent's own default. Make explicit overrides fatal if that misleads.
        let set_option =
            |client: &mut Self, options: &mut serde_json::Value, id: &str, value: &str| {
                if !option_is_advertised(options, id) {
                    return Ok(());
                }
                if !offers_value(options, id, value) {
                    eprintln!(
                        "visual-rubric: ACP agent does not offer {id}={value}; keeping its default"
                    );
                } else {
                    let request_id = client.claim_id();
                    let mut updated = client.request_until(
                        request_id,
                        "session/set_config_option",
                        serde_json::json!({
                            "sessionId": session_id,
                            "configId": id,
                            "value": value,
                        }),
                        deadline,
                        timeout,
                    )?;
                    // Some agents acknowledge changes with no usable options list.
                    // A nonempty list is a full snapshot, not a patch.
                    if updated["configOptions"]
                        .as_array()
                        .is_some_and(|options| !options.is_empty())
                    {
                        *options = updated["configOptions"].take();
                    }
                }
                Ok(())
            };

        if let Some(model) = model {
            set_option(self, &mut options, "model", model)?;
        }
        if option_is_advertised(&options, "mode") {
            // codex-acp offers `read-only`; opencode's read-only agent is `plan`.
            if let Some(mode) = ["read-only", "plan"]
                .into_iter()
                .find(|mode| offers_value(&options, "mode", mode))
            {
                set_option(self, &mut options, "mode", mode)?;
            }
        } else if let Some(modes) = response["modes"]["availableModes"].as_array() {
            if modes.iter().any(|mode| mode["id"] == "read-only") {
                let request_id = self.claim_id();
                self.request_until(
                    request_id,
                    "session/set_mode",
                    serde_json::json!({"sessionId": session_id, "modeId": "read-only"}),
                    deadline,
                    timeout,
                )?;
            }
        }
        if let Some(effort) = effort {
            if let Some(id) = ["reasoning_effort", "reasoningEffort", "effort"]
                .into_iter()
                .find(|id| option_is_advertised(&options, id))
            {
                set_option(self, &mut options, id, effort)?;
            }
        }
        Ok(())
    }

    #[cfg(any(feature = "codex-acp", feature = "pool"))]
    pub(crate) fn prompt_image_until(
        &mut self,
        prompt: &str,
        b64_png: &str,
        deadline: Instant,
        timeout: Duration,
    ) -> Result<String, PoolError> {
        self.prompt_images_until(
            prompt,
            &[("frame".to_owned(), b64_png.to_owned())],
            deadline,
            timeout,
        )
    }

    #[cfg(any(feature = "codex-acp", feature = "pool", test))]
    pub(crate) fn prompt_images(
        &mut self,
        prompt: &str,
        frames: &[(String, String)],
    ) -> Result<String, PoolError> {
        let timeout = self.timeout;
        let deadline = Instant::now()
            .checked_add(timeout)
            .unwrap_or_else(Instant::now);
        self.prompt_images_until(prompt, frames, deadline, timeout)
    }

    #[cfg(any(feature = "codex-acp", feature = "pool", test))]
    pub(crate) fn prompt_images_until(
        &mut self,
        prompt: &str,
        frames: &[(String, String)],
        deadline: Instant,
        timeout: Duration,
    ) -> Result<String, PoolError> {
        let session_id = self
            .session_id
            .clone()
            .ok_or_else(|| PoolError::Rpc("cannot prompt image before session/new".to_string()))?;
        let prompt_id = self.claim_id();
        let mut content = vec![serde_json::json!({
            "type": "text",
            "text": prompt,
        })];
        for (label, b64_png) in frames {
            content.push(serde_json::json!({
                "type": "text",
                "text": format!("Checkpoint: {label}"),
            }));
            content.push(serde_json::json!({
                "type": "image",
                "data": b64_png,
                "mimeType": "image/png",
            }));
        }
        self.prompt_until(
            prompt_id,
            &session_id,
            serde_json::json!({
                "sessionId": session_id,
                "prompt": content
            }),
            deadline,
            timeout,
        )
    }

    #[cfg(feature = "pipeline")]
    pub(crate) fn prompt_text(&mut self, prompt: &str) -> Result<String, PoolError> {
        let timeout = self.timeout;
        let deadline = Instant::now()
            .checked_add(timeout)
            .unwrap_or_else(Instant::now);
        let session_id = self
            .session_id
            .clone()
            .ok_or_else(|| PoolError::Rpc("cannot prompt text before session/new".to_string()))?;
        let prompt_id = self.claim_id();
        self.prompt_until(
            prompt_id,
            &session_id,
            serde_json::json!({
                "sessionId": session_id,
                "prompt": [
                    { "type": "text", "text": prompt }
                ]
            }),
            deadline,
            timeout,
        )
    }

    fn claim_id(&mut self) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn request_until(
        &mut self,
        id: i64,
        method: &str,
        params: serde_json::Value,
        deadline: Instant,
        timeout: Duration,
    ) -> Result<serde_json::Value, PoolError> {
        self.send_until(id, method, params, deadline, timeout)?;

        loop {
            let msg = self.read_message_until(deadline, timeout)?;
            if msg["id"].as_i64() == Some(id) {
                return rpc_result(msg);
            }
        }
    }

    fn prompt_until(
        &mut self,
        id: i64,
        session_id: &str,
        params: serde_json::Value,
        deadline: Instant,
        timeout: Duration,
    ) -> Result<String, PoolError> {
        self.send_until(id, "session/prompt", params, deadline, timeout)?;

        let mut text = String::new();
        loop {
            let msg = self.read_message_until(deadline, timeout)?;
            if msg["id"].as_i64() == Some(id) {
                rpc_result(msg)?;
                return Ok(text);
            }

            if msg["method"] == "session/update" && msg["params"]["sessionId"] == session_id {
                let update = &msg["params"]["update"];
                if update["sessionUpdate"] == "agent_message_chunk" {
                    if let Some(chunk) = update["content"]["text"].as_str() {
                        text.push_str(chunk);
                    }
                }
            }
        }
    }

    fn send_until(
        &mut self,
        id: i64,
        method: &str,
        params: serde_json::Value,
        deadline: Instant,
        timeout: Duration,
    ) -> Result<(), PoolError> {
        let remaining = self.remaining_or_timeout(deadline, timeout)?;
        let msg = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let mut payload = serde_json::to_vec(&msg)
            .map_err(|e| PoolError::Rpc(format!("serialize acp request: {e}")))?;
        payload.push(b'\n');

        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let Some(stdin_tx) = self.stdin_tx.as_ref() else {
            return Err(self.worker_crashed(deadline, "acp stdin writer closed"));
        };
        if stdin_tx.send((payload, done_tx)).is_err() {
            return Err(self.worker_crashed(deadline, "acp stdin writer disconnected"));
        }

        match done_rx.recv_timeout(remaining) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => {
                if e.kind() == io::ErrorKind::BrokenPipe
                    || matches!(self.child.try_wait(), Ok(Some(_)))
                {
                    Err(self.worker_crashed(deadline, &format!("write acp request: {e}")))
                } else {
                    self.terminate();
                    Err(PoolError::Rpc(format!("write acp request: {e}")))
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.terminate();
                Err(self.timeout_error(timeout))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(self.worker_crashed(deadline, "acp stdin writer exited"))
            }
        }
    }

    fn read_message_until(
        &mut self,
        deadline: Instant,
        timeout: Duration,
    ) -> Result<serde_json::Value, PoolError> {
        let remaining = self.remaining_or_timeout(deadline, timeout)?;
        let recv_result = match self.stdout_rx.as_ref() {
            Some(rx) => rx.recv_timeout(remaining),
            None => Err(mpsc::RecvTimeoutError::Disconnected),
        };
        match recv_result {
            Ok(Ok(Some(line))) => serde_json::from_str(&line)
                .map_err(|e| PoolError::Rpc(format!("parse acp message {line:?}: {e}"))),
            Ok(Ok(None)) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(self.worker_crashed(deadline, "acp exited before response"))
            }
            Ok(Err(e)) => {
                self.terminate();
                Err(PoolError::Rpc(format!("read acp response: {e}")))
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.terminate();
                Err(self.timeout_error(timeout))
            }
        }
    }

    fn remaining_or_timeout(
        &mut self,
        deadline: Instant,
        timeout: Duration,
    ) -> Result<Duration, PoolError> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            self.terminate();
            Err(self.timeout_error(timeout))
        } else {
            Ok(remaining)
        }
    }

    fn timeout_error(&self, timeout: Duration) -> PoolError {
        PoolError::Timeout {
            worker_id: self.worker_id,
            timeout,
        }
    }

    fn worker_crashed(&mut self, deadline: Instant, context: &str) -> PoolError {
        self.reap_after_eof(deadline);
        let stderr = self.captured_stderr();
        PoolError::WorkerCrashed {
            worker_id: self.worker_id,
            message: format!("{context}: {stderr}"),
        }
    }

    fn reap_after_eof(&mut self, deadline: Instant) {
        self.stdin_tx.take();
        self.stdout_rx.take();
        if !self.reaped {
            let grace_end = Instant::now() + EOF_REAP_GRACE;
            let wait_until = if grace_end < deadline {
                grace_end
            } else {
                deadline
            };
            let mut exited = false;
            loop {
                match self.child.try_wait() {
                    Ok(Some(_)) => {
                        exited = true;
                        break;
                    }
                    Ok(None) => {
                        let now = Instant::now();
                        if now >= wait_until {
                            break;
                        }
                        thread::sleep(EOF_REAP_POLL.min(wait_until.saturating_duration_since(now)));
                    }
                    Err(_) => break,
                }
            }
            if !exited {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
            self.reaped = true;
        }
        self.join_helper_threads();
    }

    fn terminate(&mut self) {
        self.stdin_tx.take();
        self.stdout_rx.take();
        if !self.reaped {
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.reaped = true;
        }
        self.join_helper_threads();
    }

    fn join_helper_threads(&mut self) {
        join_with_grace(&mut self.stdin_done_rx, &mut self.stdin_thread);
        join_with_grace(&mut self.stdout_done_rx, &mut self.stdout_thread);
        join_with_grace(&mut self.stderr_done_rx, &mut self.stderr_thread);
    }

    fn captured_stderr(&self) -> String {
        self.stderr_buf
            .lock()
            .map(|guard| guard.to_lossy_string())
            .unwrap_or_default()
    }
}

fn join_with_grace(done_rx: &mut Option<mpsc::Receiver<()>>, handle: &mut Option<JoinHandle<()>>) {
    let completed = match done_rx.take() {
        Some(rx) => !matches!(
            rx.recv_timeout(THREAD_JOIN_GRACE),
            Err(mpsc::RecvTimeoutError::Timeout)
        ),
        None => true,
    };
    if completed {
        if let Some(thread) = handle.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for AcpClient {
    fn drop(&mut self) {
        self.terminate();
    }
}

fn rpc_result(msg: serde_json::Value) -> Result<serde_json::Value, PoolError> {
    if let Some(error) = msg.get("error") {
        let message = error.to_string();
        let lowered = message.to_ascii_lowercase();
        if lowered.contains("usage limit") || lowered.contains("quota") {
            Err(PoolError::QuotaExceeded)
        } else if lowered.contains("rate limit") {
            Err(PoolError::RateLimited {
                retry_after: parse_retry_after(error),
            })
        } else {
            Err(PoolError::Rpc(format!("acp rpc error: {error}")))
        }
    } else {
        Ok(msg["result"].clone())
    }
}

fn parse_retry_after(error: &serde_json::Value) -> Option<std::time::Duration> {
    let candidates = [
        &error["retry_after"],
        &error["retryAfter"],
        &error["data"]["retry_after"],
        &error["data"]["retryAfter"],
    ];
    for candidate in candidates {
        if let Some(seconds) = candidate.as_u64() {
            return Some(std::time::Duration::from_secs(seconds));
        }
        if let Some(seconds) = candidate.as_f64() {
            if seconds.is_finite() && seconds >= 0.0 {
                return Some(std::time::Duration::from_secs_f64(seconds));
            }
        }
        if let Some(value) = candidate.as_str() {
            if let Ok(seconds) = value.parse::<u64>() {
                return Some(std::time::Duration::from_secs(seconds));
            }
        }
    }
    None
}

fn option_is_advertised(options: &serde_json::Value, id: &str) -> bool {
    options
        .as_array()
        .is_some_and(|options| options.iter().any(|option| option["id"] == id))
}

/// Whether the agent advertises `value` for the config option `id`:
/// listed in its flat or grouped options, or the option lists none.
fn offers_value(options: &serde_json::Value, id: &str, value: &str) -> bool {
    options
        .as_array()
        .into_iter()
        .flatten()
        .filter(|option| option["id"] == id)
        .any(|option| {
            let entries = option["options"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            entries.is_empty()
                || entries.iter().any(|entry| {
                    entry["value"] == value
                        || entry["options"]
                            .as_array()
                            .is_some_and(|group| group.iter().any(|item| item["value"] == value))
                })
        })
}

#[cfg(test)]
mod tests {
    use super::{AcpClient, MAX_STDERR_BYTES, offers_value};
    #[cfg(unix)]
    use crate::PoolError;
    #[cfg(unix)]
    use std::path::Path;
    #[cfg(unix)]
    use std::time::{Duration, Instant};

    #[test]
    fn mode_values_come_from_the_advertised_select() {
        let opencode = serde_json::json!([{
            "id": "mode",
            "type": "select",
            "options": [{"value": "build"}, {"value": "plan"}],
        }]);
        assert!(!offers_value(&opencode, "mode", "read-only"));
        assert!(offers_value(&opencode, "mode", "plan"));

        let grouped = serde_json::json!([{
            "id": "mode",
            "options": [{"group": "safe", "options": [{"value": "read-only"}]}],
        }]);
        assert!(offers_value(&grouped, "mode", "read-only"));

        let unlisted = serde_json::json!([{"id": "model", "options": []}]);
        assert!(offers_value(&unlisted, "model", "anything"));
        assert!(!offers_value(&unlisted, "mode", "read-only"));
    }

    #[cfg(unix)]
    fn process_exists(pid: u32) -> bool {
        let proc_dir = format!("/proc/{pid}");
        if Path::new("/proc").is_dir() {
            return Path::new(&proc_dir).exists();
        }
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .is_ok_and(|status| status.success())
    }

    #[cfg(unix)]
    #[test]
    fn hung_child_is_killed_and_reaped_on_timeout() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let pid_file = temp.path().join("child.pid");
        let script = format!(
            "printf '%s\\n' \"$$\" > '{}'; exec sleep 30",
            pid_file.display()
        );
        let timeout = Duration::from_millis(200);
        let mut client = AcpClient::spawn_with_timeout(
            Path::new("/bin/sh"),
            &["-c".to_string(), script],
            &[],
            None,
            timeout,
            7,
        )
        .expect("spawn hung sh");

        let wait_pid = Instant::now();
        let pid: u32 = loop {
            if let Some(pid) = std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
            {
                break pid;
            }
            assert!(
                wait_pid.elapsed() < Duration::from_secs(2),
                "child did not write pid file in time"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(process_exists(pid), "child pid {pid} should be running");

        let start = Instant::now();
        let err = client
            .start_session(None, None, None)
            .expect_err("hung child must time out");
        assert_eq!(
            err,
            PoolError::Timeout {
                worker_id: 7,
                timeout,
            }
        );
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "timeout took too long: {:?}",
            start.elapsed()
        );
        assert!(
            !process_exists(pid),
            "timed-out child pid {pid} should be killed and reaped (not alive or zombie)"
        );
        assert!(client.reaped, "AcpClient should mark child as reaped");
    }

    #[cfg(unix)]
    #[test]
    fn hung_child_during_prompt_is_killed_and_reaped_on_timeout() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let pid_file = temp.path().join("prompt-hang.pid");
        let script = format!(
            r#"
printf '%s\n' "$$" > '{}'
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{{"jsonrpc":"2.0","id":1,"result":{{}}}}\n'
      ;;
    *'"method":"session/new"'*)
      printf '{{"jsonrpc":"2.0","id":2,"result":{{"sessionId":"s1","configOptions":[]}}}}\n'
      ;;
    *'"method":"session/prompt"'*)
      exec sleep 30
      ;;
  esac
done
"#,
            pid_file.display()
        );
        let mut client = AcpClient::spawn_with_timeout(
            Path::new("/bin/sh"),
            &["-c".to_string(), script],
            &[],
            None,
            Duration::from_secs(5),
            9,
        )
        .expect("spawn prompt-hang sh");

        client
            .start_session(None, None, None)
            .expect("handshake should succeed");
        let pid: u32 = std::fs::read_to_string(&pid_file)
            .expect("pid file")
            .trim()
            .parse()
            .expect("numeric pid");
        assert!(process_exists(pid), "child pid {pid} should be running");

        let prompt_timeout = Duration::from_millis(200);
        let deadline = Instant::now() + prompt_timeout;
        let start = Instant::now();
        let err = client
            .prompt_images_until(
                "hang please",
                &[("frame".to_string(), "AAAA".to_string())],
                deadline,
                prompt_timeout,
            )
            .expect_err("hung prompt must time out");
        assert_eq!(
            err,
            PoolError::Timeout {
                worker_id: 9,
                timeout: prompt_timeout,
            }
        );
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "prompt timeout took too long: {:?}",
            start.elapsed()
        );
        assert!(
            !process_exists(pid),
            "timed-out child pid {pid} should be killed and reaped"
        );
    }

    #[cfg(unix)]
    #[test]
    fn large_stderr_output_drains_concurrently_without_deadlock() {
        let script = r#"
emit_stderr() {
  # Emit >256 KiB to stderr (4x Linux 64 KiB pipe buffer) before answering stdout.
  dd if=/dev/zero bs=4096 count=72 2>/dev/null | tr '\0' 'E' >&2
}
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      emit_stderr
      printf '{"jsonrpc":"2.0","id":1,"result":{}}\n'
      ;;
    *'"method":"session/new"'*)
      emit_stderr
      printf '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s1","configOptions":[]}}\n'
      ;;
    *'"method":"session/prompt"'*)
      emit_stderr
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"text":"{\"verdict\":\"pass\",\"reason\":\"ok\",\"anomalies\":[]}"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{}}'
      ;;
  esac
done
"#;
        let mut client = AcpClient::spawn_with_timeout(
            Path::new("/bin/sh"),
            &["-c".to_string(), script.to_string()],
            &[],
            None,
            Duration::from_secs(5),
            usize::MAX,
        )
        .expect("spawn noisy sh");

        client
            .start_session(None, None, None)
            .expect("handshake should succeed despite large stderr");
        let text = client
            .prompt_images("check", &[("frame".to_string(), "AAAA".to_string())])
            .expect("prompt should succeed despite large stderr");
        assert!(
            text.contains("\"verdict\":\"pass\""),
            "unexpected text: {text}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn crash_with_large_stderr_retains_bounded_tail() {
        let script = r#"
dd if=/dev/zero bs=4096 count=32 2>/dev/null | tr '\0' 'X' >&2
printf 'FINAL_STDERR_SENTINEL\n' >&2
exit 2
"#;
        let mut client = AcpClient::spawn_with_timeout(
            Path::new("/bin/sh"),
            &["-c".to_string(), script.to_string()],
            &[],
            None,
            Duration::from_secs(5),
            3,
        )
        .expect("spawn crashing sh");

        let err = client
            .start_session(None, None, None)
            .expect_err("crashing child should fail");
        match err {
            PoolError::WorkerCrashed { worker_id, message } => {
                assert_eq!(worker_id, 3);
                assert!(
                    message.contains("FINAL_STDERR_SENTINEL"),
                    "missing stderr tail sentinel: {message}"
                );
                assert!(
                    message.len() <= MAX_STDERR_BYTES + 256,
                    "stderr message not bounded: {} bytes",
                    message.len()
                );
            }
            other => panic!("expected WorkerCrashed, got {other:?}"),
        }
    }
}
