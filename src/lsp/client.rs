use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use lsp_types::{Diagnostic, PublishDiagnosticsParams, Uri};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin};
use tokio::sync::{oneshot, Mutex, Notify};

use crate::ast::languages::LangId;
use crate::lsp::registry::{LspFamily, ResolvedLspCommand};
use crate::util::paths::{lsp_uri_to_path, normalize_existing_path, path_to_lsp_uri};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const MAX_LSP_FRAME_BYTES: usize = 32 * 1024 * 1024;
const MAX_STDERR_LINES: usize = 20;

#[derive(Debug, Clone)]
struct OpenedDoc {
    version: i32,
    mtime: Option<SystemTime>,
    content_hash: u64,
}

struct SharedState {
    pending: Mutex<HashMap<String, oneshot::Sender<Result<Value, String>>>>,
    diagnostics: Mutex<HashMap<String, (u64, Vec<Diagnostic>)>>,
    diag_seq: AtomicI64,
    diag_notify: Notify,
    active_progress: Mutex<HashSet<String>>,
    ra_quiescent: AtomicBool,
    progress_notify: Notify,
    stderr_tail: Mutex<VecDeque<String>>,
    exited: AtomicBool,
}

pub struct LspClient {
    pub family: LspFamily,
    pub root_dir: PathBuf,
    pub root_uri: Uri,
    pub started_at: Instant,
    pub server_version: String,
    last_used_ms: AtomicU64,
    last_edit_ms: AtomicU64,
    last_edit_diag_seq: AtomicU64,
    writer: Arc<Mutex<ChildStdin>>,
    child: Mutex<Child>,
    state: Arc<SharedState>,
    open_docs: Mutex<HashMap<String, OpenedDoc>>,
    next_id: AtomicI64,
    capabilities: Value,
}

impl LspClient {
    pub async fn spawn_and_initialize(
        family: LspFamily,
        cmd_spec: &ResolvedLspCommand,
        root_dir: PathBuf,
        init_timeout: Duration,
    ) -> Result<Arc<Self>, String> {
        let clean_root = normalize_existing_path(&root_dir);
        let root_uri = path_to_lsp_uri(&clean_root)?;

        let mut cmd = tokio::process::Command::new(&cmd_spec.program);
        cmd.args(&cmd_spec.args)
            .current_dir(&clean_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let mut child = cmd.spawn().map_err(|e| {
            format!(
                "failed to spawn LSP server '{}': {e}",
                cmd_spec.program.display()
            )
        })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "failed to capture LSP stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "failed to capture LSP stdout".to_string())?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "failed to capture LSP stderr".to_string())?;

        let writer = Arc::new(Mutex::new(stdin));
        let state = Arc::new(SharedState {
            pending: Mutex::new(HashMap::new()),
            diagnostics: Mutex::new(HashMap::new()),
            diag_seq: AtomicI64::new(0),
            diag_notify: Notify::new(),
            active_progress: Mutex::new(HashSet::new()),
            ra_quiescent: AtomicBool::new(family != LspFamily::Rust),
            progress_notify: Notify::new(),
            stderr_tail: Mutex::new(VecDeque::with_capacity(MAX_STDERR_LINES)),
            exited: AtomicBool::new(false),
        });

        let root_name = clean_root
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("workspace")
            .to_string();

        spawn_stderr_reader(stderr, Arc::clone(&state));
        spawn_stdout_reader(
            stdout,
            Arc::clone(&writer),
            Arc::clone(&state),
            root_uri.as_str().to_string(),
            root_name.clone(),
        );

        let mut temp_client = Self {
            family,
            root_dir: clean_root,
            root_uri: root_uri.clone(),
            started_at: Instant::now(),
            server_version: cmd_spec.version_line.clone(),
            last_used_ms: AtomicU64::new(0),
            last_edit_ms: AtomicU64::new(0),
            last_edit_diag_seq: AtomicU64::new(0),
            writer,
            child: Mutex::new(child),
            state,
            open_docs: Mutex::new(HashMap::new()),
            next_id: AtomicI64::new(1),
            capabilities: Value::Null,
        };

        let init_params = json!({
            "processId": std::process::id(),
            "clientInfo": {
                "name": "agy-intel",
                "version": env!("CARGO_PKG_VERSION")
            },
            "rootUri": root_uri.as_str(),
            "workspaceFolders": [
                {
                    "uri": root_uri.as_str(),
                    "name": root_name
                }
            ],
            "capabilities": {
                "window": {
                    "workDoneProgress": true
                },
                "workspace": {
                    "workspaceFolders": true,
                    "configuration": true,
                    "didChangeWatchedFiles": {
                        "dynamicRegistration": false
                    },
                    "symbol": {}
                },
                "textDocument": {
                    "synchronization": {
                        "dynamicRegistration": false,
                        "willSave": false,
                        "didSave": true
                    },
                    "definition": { "linkSupport": true },
                    "typeDefinition": { "linkSupport": true },
                    "implementation": { "linkSupport": true },
                    "references": {},
                    "hover": { "contentFormat": ["markdown", "plaintext"] },
                    "documentSymbol": { "hierarchicalDocumentSymbolSupport": true },
                    "callHierarchy": { "dynamicRegistration": false },
                    "rename": { "prepareSupport": true },
                    "publishDiagnostics": { "relatedInformation": true },
                    "diagnostic": { "dynamicRegistration": false }
                },
                "experimental": {
                    "serverStatusNotification": true
                }
            }
        });

        let init_result = temp_client
            .request("initialize", init_params, init_timeout)
            .await?;
        temp_client.capabilities = init_result
            .get("capabilities")
            .cloned()
            .unwrap_or(Value::Null);
        temp_client.notify("initialized", json!({})).await?;
        temp_client.touch();

        Ok(Arc::new(temp_client))
    }

    pub fn touch(&self) {
        let now_ms = self.started_at.elapsed().as_millis() as u64;
        self.last_used_ms.store(now_ms, Ordering::Release);
    }

    fn record_workspace_mutation(&self) {
        let now_ms = self.started_at.elapsed().as_millis() as u64;
        let cur_seq = self.state.diag_seq.load(Ordering::Acquire).max(0) as u64;
        self.last_edit_diag_seq.store(cur_seq, Ordering::Release);
        self.last_edit_ms.store(now_ms, Ordering::Release);
    }

    pub fn idle_duration(&self) -> Duration {
        let now_ms = self.started_at.elapsed().as_millis() as u64;
        let last = self.last_used_ms.load(Ordering::Acquire);
        Duration::from_millis(now_ms.saturating_sub(last))
    }

    pub fn is_alive(&self) -> bool {
        !self.state.exited.load(Ordering::Acquire)
    }

    pub async fn cached_diag_file_count(&self) -> usize {
        self.state.diagnostics.lock().await.len()
    }

    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        self.touch();
        let deadline = Instant::now() + timeout;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(format!(
                    "LSP request '{method}' timed out after {}s",
                    timeout.as_secs()
                ));
            }
            match self.request_once(method, params.clone(), deadline - now).await {
                Ok(val) => {
                    self.touch();
                    return Ok(val);
                }
                Err(err)
                    if (err.contains("LSP error (-32801)")
                        || err.contains("LSP error (-32802)"))
                        && Instant::now() + Duration::from_millis(250) < deadline =>
                {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                Err(err) => return Err(err),
            }
        }
    }

    async fn request_once(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        if !self.is_alive() {
            return Err(self.dead_server_error(method).await);
        }
        let id_num = self.next_id.fetch_add(1, Ordering::Relaxed);
        let id_key = id_num.to_string();
        let (tx, rx) = oneshot::channel();
        self.state.pending.lock().await.insert(id_key.clone(), tx);

        let payload = json!({
            "jsonrpc": "2.0",
            "id": id_num,
            "method": method,
            "params": params
        });

        if let Err(err) = write_lsp_frame(&self.writer, &payload).await {
            self.state.pending.lock().await.remove(&id_key);
            return Err(err);
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(self.dead_server_error(method).await),
            Err(_) => {
                self.state.pending.lock().await.remove(&id_key);
                let _ = self
                    .notify("$/cancelRequest", json!({ "id": id_num }))
                    .await;
                Err(format!(
                    "LSP request '{method}' timed out after {}s",
                    timeout.as_secs()
                ))
            }
        }
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        self.touch();
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        });
        write_lsp_frame(&self.writer, &payload).await
    }

    pub async fn sync_document(
        &self,
        path: &Path,
        lang: LangId,
    ) -> Result<(Uri, String, bool), String> {
        self.touch();
        let clean = normalize_existing_path(path);
        let uri = path_to_lsp_uri(&clean)?;
        let key = normalized_path_key(&clean);

        let bytes = tokio::fs::read(&clean)
            .await
            .map_err(|e| format!("failed to read '{}': {e}", clean.display()))?;
        let text = String::from_utf8(bytes)
            .map_err(|_| format!("non-UTF-8 file '{}'", clean.display()))?;
        let mtime = tokio::fs::metadata(&clean)
            .await
            .ok()
            .and_then(|m| m.modified().ok());
        let hash = hash_str(&text);

        let mut docs = self.open_docs.lock().await;
        if let Some(entry) = docs.get_mut(&key) {
            if entry.content_hash != hash || entry.mtime != mtime {
                entry.version += 1;
                entry.mtime = mtime;
                entry.content_hash = hash;
                let version = entry.version;
                drop(docs);
                self.record_workspace_mutation();
                self.notify(
                    "textDocument/didChange",
                    json!({
                        "textDocument": {
                            "uri": uri.as_str(),
                            "version": version
                        },
                        "contentChanges": [
                            { "text": text }
                        ]
                    }),
                )
                .await?;
                self.notify(
                    "textDocument/didSave",
                    json!({
                        "textDocument": { "uri": uri.as_str() }
                    }),
                )
                .await?;
                return Ok((uri, text, true));
            }
            return Ok((uri, text, false));
        }

        docs.insert(
            key,
            OpenedDoc {
                version: 1,
                mtime,
                content_hash: hash,
            },
        );
        drop(docs);
        self.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": {
                    "uri": uri.as_str(),
                    "languageId": lang.lsp_language_id(),
                    "version": 1,
                    "text": text
                }
            }),
        )
        .await?;

        Ok((uri, text, true))
    }

    pub async fn notify_watched_files(&self, changes: &[(PathBuf, u8)]) {
        if !self.is_alive() || changes.is_empty() {
            return;
        }
        self.touch();
        self.record_workspace_mutation();

        let mut file_events = Vec::with_capacity(changes.len());
        for (path, change_type) in changes {
            let clean = normalize_existing_path(path);
            let Ok(uri) = path_to_lsp_uri(&clean) else {
                continue;
            };
            file_events.push(json!({
                "uri": uri.as_str(),
                "type": *change_type
            }));

            let key = normalized_path_key(&clean);
            if *change_type == 3 {
                let removed = self.open_docs.lock().await.remove(&key).is_some();
                if removed {
                    let _ = self
                        .notify(
                            "textDocument/didClose",
                            json!({ "textDocument": { "uri": uri.as_str() } }),
                        )
                        .await;
                }
                continue;
            }

            let is_open = self.open_docs.lock().await.contains_key(&key);
            if is_open && clean.is_file() {
                if let Ok(bytes) = tokio::fs::read(&clean).await {
                    if let Ok(text) = String::from_utf8(bytes) {
                        let mtime = tokio::fs::metadata(&clean)
                            .await
                            .ok()
                            .and_then(|m| m.modified().ok());
                        let hash = hash_str(&text);
                        let mut next_ver = None;
                        {
                            let mut docs = self.open_docs.lock().await;
                            if let Some(entry) = docs.get_mut(&key) {
                                if entry.content_hash != hash || entry.mtime != mtime {
                                    entry.version += 1;
                                    entry.mtime = mtime;
                                    entry.content_hash = hash;
                                    next_ver = Some(entry.version);
                                }
                            }
                        }
                        if let Some(version) = next_ver {
                            let _ = self
                                .notify(
                                    "textDocument/didChange",
                                    json!({
                                        "textDocument": {
                                            "uri": uri.as_str(),
                                            "version": version
                                        },
                                        "contentChanges": [{ "text": text }]
                                    }),
                                )
                                .await;
                            let _ = self
                                .notify(
                                    "textDocument/didSave",
                                    json!({
                                        "textDocument": { "uri": uri.as_str() }
                                    }),
                                )
                                .await;
                        }
                    }
                }
            }
        }

        if !file_events.is_empty() {
            let _ = self
                .notify(
                    "workspace/didChangeWatchedFiles",
                    json!({ "changes": file_events }),
                )
                .await;
        }
    }

    pub async fn wait_for_indexing(&self, max_wait: Duration) {
        let deadline = Instant::now() + max_wait;
        loop {
            let notified = self.state.progress_notify.notified();
            {
                let quiescent = self.state.ra_quiescent.load(Ordering::Acquire);
                let active = self.state.active_progress.lock().await;
                if quiescent && active.is_empty() {
                    return;
                }
            }
            let now = Instant::now();
            if now >= deadline || !self.is_alive() {
                return;
            }
            let remaining = deadline - now;
            let _ = tokio::time::timeout(remaining.min(Duration::from_millis(500)), notified).await;
        }
    }

    pub async fn fetch_file_diagnostics(
        &self,
        path: &Path,
        lang: LangId,
        timeout: Duration,
    ) -> Result<Vec<Diagnostic>, String> {
        self.touch();
        let clean = normalize_existing_path(path);
        let key = normalized_path_key(&clean);
        let seq_before = self.state.diag_seq.load(Ordering::Acquire) as u64;
        let (uri, _, changed_or_opened) = self.sync_document(&clean, lang).await?;
        self.wait_for_indexing(timeout).await;

        if self.capabilities.get("diagnosticProvider").is_some() {
            let pull_res = self
                .request(
                    "textDocument/diagnostic",
                    json!({
                        "textDocument": { "uri": uri.as_str() }
                    }),
                    timeout,
                )
                .await;
            if let Ok(val) = pull_res {
                if let Some(items) = val.get("items") {
                    if let Ok(parsed) = serde_json::from_value::<Vec<Diagnostic>>(items.clone()) {
                        let seq = (self.state.diag_seq.fetch_add(1, Ordering::AcqRel) + 1) as u64;
                        self.state
                            .diagnostics
                            .lock()
                            .await
                            .insert(key, (seq, parsed.clone()));
                        return Ok(parsed);
                    }
                } else if val
                    .get("kind")
                    .and_then(Value::as_str)
                    .is_some_and(|k| k == "unchanged")
                {
                    if let Some((_, cached)) = self.state.diagnostics.lock().await.get(&key) {
                        return Ok(cached.clone());
                    }
                }
            }
        }

        let now_ms = self.started_at.elapsed().as_millis() as u64;
        let edit_ms = self.last_edit_ms.load(Ordering::Acquire);
        let edit_seq = self.last_edit_diag_seq.load(Ordering::Acquire);
        let recent_workspace_edit = edit_ms > 0 && now_ms.saturating_sub(edit_ms) < 3500;
        let min_fresh_seq = if recent_workspace_edit {
            seq_before.max(edit_seq)
        } else {
            seq_before
        };

        let wait_cap = if !changed_or_opened && recent_workspace_edit {
            timeout.min(Duration::from_millis(2500))
        } else {
            timeout.min(Duration::from_secs(12))
        };
        let deadline = Instant::now() + wait_cap;
        let mut settled_empty = false;
        loop {
            let diag_fut = self.state.diag_notify.notified();
            let prog_fut = self.state.progress_notify.notified();
            let busy = !self.state.active_progress.lock().await.is_empty()
                || !self.state.ra_quiescent.load(Ordering::Acquire);

            if !busy {
                let candidate = {
                    let map = self.state.diagnostics.lock().await;
                    map.get(&key).cloned()
                };
                if let Some((seq, diags)) = candidate {
                    let is_fresh = seq > min_fresh_seq
                        || (!changed_or_opened
                            && !recent_workspace_edit
                            && self.started_at.elapsed() > Duration::from_secs(2));
                    if is_fresh {
                        if diags.is_empty()
                            && (changed_or_opened || recent_workspace_edit)
                            && !settled_empty
                        {
                            settled_empty = true;
                            let settle_wait = deadline
                                .saturating_duration_since(Instant::now())
                                .min(Duration::from_millis(180));
                            if !settle_wait.is_zero() {
                                let _ = tokio::time::timeout(settle_wait, async {
                                    tokio::select! {
                                        _ = diag_fut => {}
                                        _ = prog_fut => {}
                                    }
                                })
                                .await;
                            }
                            let rem = deadline.saturating_duration_since(Instant::now());
                            if !rem.is_zero() {
                                self.wait_for_indexing(rem).await;
                            }
                            continue;
                        }
                        return Ok(diags);
                    }
                }
            }

            let now = Instant::now();
            if now >= deadline || !self.is_alive() {
                break;
            }
            let _ = tokio::time::timeout(deadline - now, async {
                tokio::select! {
                    _ = diag_fut => {}
                    _ = prog_fut => {}
                }
            })
            .await;
        }

        let map = self.state.diagnostics.lock().await;
        Ok(map
            .get(&key)
            .map(|(_, d)| d.clone())
            .unwrap_or_default())
    }

    pub async fn shutdown(&self) {
        if self.is_alive() {
            let _ = self
                .request("shutdown", Value::Null, Duration::from_secs(2))
                .await;
            let _ = self.notify("exit", Value::Null).await;
        }
        self.state.exited.store(true, Ordering::Release);
        let mut child = self.child.lock().await;
        let child_pid = child.id();
        if tokio::time::timeout(Duration::from_millis(350), child.wait())
            .await
            .is_err()
        {
            #[cfg(windows)]
            if let Some(pid) = child_pid {
                let mut tk = tokio::process::Command::new("taskkill.exe");
                tk.args(["/PID", &pid.to_string(), "/T", "/F"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .creation_flags(CREATE_NO_WINDOW);
                let _ = tk.status().await;
            }
            let _ = child.kill().await;
        }
    }

    async fn dead_server_error(&self, method: &str) -> String {
        let tail: Vec<String> = self.state.stderr_tail.lock().await.iter().cloned().collect();
        if tail.is_empty() {
            format!(
                "LSP server ({}) exited before completing '{method}'",
                self.family.as_str()
            )
        } else {
            format!(
                "LSP server ({}) exited during '{method}': {}",
                self.family.as_str(),
                tail.join(" | ")
            )
        }
    }
}

pub fn normalized_path_key(path: &Path) -> String {
    let clean = normalize_existing_path(path);
    let s = clean.to_string_lossy().replace('\\', "/");
    #[cfg(windows)]
    {
        s.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        s
    }
}

fn hash_str(s: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut hasher);
    hasher.finish()
}

async fn write_lsp_frame(writer: &Arc<Mutex<ChildStdin>>, msg: &Value) -> Result<(), String> {
    let body = serde_json::to_vec(msg).map_err(|e| format!("LSP serialize failed: {e}"))?;
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    let mut stdin = writer.lock().await;
    stdin
        .write_all(header.as_bytes())
        .await
        .map_err(|e| format!("LSP stdin write failed: {e}"))?;
    stdin
        .write_all(&body)
        .await
        .map_err(|e| format!("LSP stdin body write failed: {e}"))?;
    stdin
        .flush()
        .await
        .map_err(|e| format!("LSP stdin flush failed: {e}"))?;
    Ok(())
}

fn spawn_stderr_reader(stderr: tokio::process::ChildStderr, state: Arc<SharedState>) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let mut buf = state.stderr_tail.lock().await;
            if buf.len() >= MAX_STDERR_LINES {
                buf.pop_front();
            }
            buf.push_back(trimmed.chars().take(160).collect());
        }
    });
}

fn spawn_stdout_reader(
    stdout: tokio::process::ChildStdout,
    writer: Arc<Mutex<ChildStdin>>,
    state: Arc<SharedState>,
    root_uri: String,
    root_name: String,
) {
    tokio::spawn(async move {
        let mut reader = BufReader::new(stdout);
        let mut line_buf = String::new();

        loop {
            let mut content_len: Option<usize> = None;
            loop {
                line_buf.clear();
                match reader.read_line(&mut line_buf).await {
                    Ok(0) | Err(_) => {
                        mark_exited(&state).await;
                        return;
                    }
                    Ok(_) => {}
                }
                let trimmed = line_buf.trim();
                if trimmed.is_empty() {
                    if content_len.is_some() {
                        break;
                    }
                    continue;
                }
                if let Some(rest) = trimmed
                    .to_ascii_lowercase()
                    .strip_prefix("content-length:")
                {
                    if let Ok(n) = rest.trim().parse::<usize>() {
                        content_len = Some(n);
                    }
                }
            }

            let Some(len) = content_len else {
                continue;
            };
            if len > MAX_LSP_FRAME_BYTES {
                mark_exited(&state).await;
                return;
            }

            let mut body = vec![0u8; len];
            if reader.read_exact(&mut body).await.is_err() {
                mark_exited(&state).await;
                return;
            }

            let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                continue;
            };

            handle_incoming_message(msg, &writer, &state, &root_uri, &root_name).await;
        }
    });
}

async fn mark_exited(state: &SharedState) {
    state.exited.store(true, Ordering::Release);
    let mut pending = state.pending.lock().await;
    for (_, tx) in pending.drain() {
        let _ = tx.send(Err("LSP server stream closed".to_string()));
    }
    state.diag_notify.notify_waiters();
    state.progress_notify.notify_waiters();
}

async fn handle_incoming_message(
    msg: Value,
    writer: &Arc<Mutex<ChildStdin>>,
    state: &Arc<SharedState>,
    root_uri: &str,
    root_name: &str,
) {
    let has_id = msg.get("id").is_some() && !msg["id"].is_null();
    let method = msg.get("method").and_then(Value::as_str);

    if has_id && method.is_some() {
        let req_id = msg["id"].clone();
        let m = method.unwrap_or("");
        let result = match m {
            "workspace/configuration" => {
                let count = msg
                    .pointer("/params/items")
                    .and_then(Value::as_array)
                    .map(|a| a.len())
                    .unwrap_or(1);
                Value::Array(vec![json!({}); count])
            }
            "workspace/workspaceFolders" => json!([
                { "uri": root_uri, "name": root_name }
            ]),
            _ => Value::Null,
        };
        let reply = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": result
        });
        let _ = write_lsp_frame(writer, &reply).await;
        return;
    }

    if has_id {
        let id_key = value_id_to_key(&msg["id"]);
        if let Some(tx) = state.pending.lock().await.remove(&id_key) {
            if let Some(err_obj) = msg.get("error") {
                let code = err_obj.get("code").and_then(Value::as_i64).unwrap_or(-1);
                let emsg = err_obj
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("LSP error");
                let _ = tx.send(Err(format!("LSP error ({code}): {emsg}")));
            } else {
                let result = msg.get("result").cloned().unwrap_or(Value::Null);
                let _ = tx.send(Ok(result));
            }
        }
        return;
    }

    if let Some(m) = method {
        match m {
            "textDocument/publishDiagnostics" => {
                if let Some(params_val) = msg.get("params") {
                    if let Ok(parsed) =
                        serde_json::from_value::<PublishDiagnosticsParams>(params_val.clone())
                    {
                        let key = lsp_uri_to_path(&parsed.uri)
                            .map(|p| normalized_path_key(&p))
                            .unwrap_or_else(|| parsed.uri.as_str().to_ascii_lowercase());
                        let seq = (state.diag_seq.fetch_add(1, Ordering::AcqRel) + 1) as u64;
                        state
                            .diagnostics
                            .lock()
                            .await
                            .insert(key, (seq, parsed.diagnostics));
                        state.diag_notify.notify_waiters();
                    }
                }
            }
            "experimental/serverStatus" => {
                if let Some(q) = msg.pointer("/params/quiescent").and_then(Value::as_bool) {
                    state.ra_quiescent.store(q, Ordering::Release);
                    if q {
                        state.progress_notify.notify_waiters();
                    }
                }
            }
            "$/progress" => {
                if let Some(params) = msg.get("params") {
                    let token = params
                        .get("token")
                        .map(value_id_to_key)
                        .unwrap_or_default();
                    let kind = params
                        .pointer("/value/kind")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if !token.is_empty() {
                        let mut active = state.active_progress.lock().await;
                        if kind == "begin" {
                            active.insert(token);
                        } else if kind == "end" {
                            active.remove(&token);
                            if active.is_empty() {
                                drop(active);
                                state.progress_notify.notify_waiters();
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

fn value_id_to_key(v: &Value) -> String {
    match v {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}
