// not Bend: BUADive implements its Codex app-server transport and tests in Rust.
use crate::discovery::{account_env, command_for_provider, resolve_executable, spawn_cli_command};
use crate::types::{ChatImage, TurnDelta, TurnRequest, TurnResponse};
use anyhow::{anyhow, Context, Result};
use buadive_core::{ProviderKind, ReasoningEffort};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin};
use tokio::sync::{mpsc, oneshot, Mutex, Notify};

#[derive(Debug, Clone)]
struct StandbyThread {
    thread_id: String,
    model: String,
    effort: ReasoningEffort,
    system_prompt: String,
}

#[derive(Debug)]
struct TurnDone {
    status: String,
    error: Option<String>,
    fallback_text: String,
}

const TURN_TIMEOUT: Duration = Duration::from_secs(45);
/// A lookup can wait for another agent to finish its answer.
const LOOKUP_TURN_TIMEOUT: Duration = Duration::from_secs(240);

struct ActiveTurn {
    thread_id: String,
    uses_mcp: bool,
    turn_id: Option<String>,
    delta_tx: mpsc::UnboundedSender<TurnDelta>,
    fallback_text: String,
    done_tx: Option<oneshot::Sender<TurnDone>>,
}

// Interrupting a turn can leave late events on the same warm thread.
fn matches_turn(expected: Option<&str>, received: Option<&str>) -> bool {
    matches!((expected, received), (Some(a), Some(b)) if !a.is_empty() && a == b)
}

#[cfg(test)]
#[test]
fn warm_thread_drops_unbound_and_previous_turn_events() {
    assert!(matches_turn(Some("new"), Some("new")));
    assert!(!matches_turn(Some("new"), Some("old")));
    assert!(!matches_turn(None, Some("old")));
    assert!(!matches_turn(Some("new"), None));
    assert!(!matches_turn(Some(""), Some("")));
}

/// Persistent warm JSON-RPC 2.0 client for `codex app-server --listen stdio://`.
/// Eliminates cold `codex exec` process spawns (~6-10s/turn), preserves OpenAI prompt KV-cache
/// across turns on a persistent thread, overrides Codex's heavy coding base instructions with
/// BUA Dive's compact `SYSTEM_PROMPT`, streams live deltas, and supports instant `turn/interrupt`.
pub struct WarmCodexClient {
    pub(crate) isolated: bool,
    prefer_ultrafast: bool,
    cwd: PathBuf,
    stdin: Arc<Mutex<ChildStdin>>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>>,
    active_turn: Arc<Mutex<Option<ActiveTurn>>>,
    /// An interrupted turn whose end Codex has not reported yet. A new turn has to wait for it,
    /// otherwise Codex adds the new request to the old answer.
    interrupted_turn: Arc<Mutex<Option<String>>>,
    turn_done_notify: Arc<Notify>,
    next_id: AtomicU64,
    child: Arc<Mutex<Option<Child>>>,
    active_thread_id: Arc<Mutex<Option<String>>>,
    active_model: Arc<Mutex<String>>,
    active_effort: Arc<Mutex<ReasoningEffort>>,
    active_system_prompt: Arc<Mutex<String>>,
    standby_thread: Arc<Mutex<Option<StandbyThread>>>,
}

fn isolated_thread_config(config: &Value, skills: &Value) -> Result<Value> {
    // An empty map merges with the user's entries. Override every server explicitly.
    let servers = config.pointer("/config/mcp_servers").and_then(Value::as_object)
        .context("Codex did not return its effective MCP configuration")?;
    let disabled = servers.keys().map(|name| (name.clone(), json!({"enabled": false})))
        .collect::<serde_json::Map<_, _>>();
    let groups = skills["data"].as_array().filter(|v| v.len() == 1)
        .context("Codex did not report skills for this directory")?;
    let paths = groups[0]["skills"].as_array().context("Incomplete Codex skills response")?;
    let mut rules = Vec::with_capacity(paths.len());
    for skill in paths {
        let path = skill["path"].as_str().filter(|s| !s.is_empty())
            .context("Codex reported a skill without a path")?;
        rules.push(json!({"path": path, "enabled": false}));
    }
    Ok(json!({
        "notify": [], "mcp_servers": disabled,
        "skills.config": rules, "skills.include_instructions": false,
        "skills.bundled.enabled": false, "cloud.skills.enabled": false,
        "features.apps": false, "features.plugins": false, "features.hooks": false
    }))
}

impl WarmCodexClient {
    pub(crate) async fn connect_isolated(account: Option<uuid::Uuid>) -> Result<Self> {
        // Keep the user's existing login, model cache and managed policies. Do not retry
        // without these flags on older CLIs that do not support them.
        let mut client = Self::connect_with_args(account, &[
            "app-server", "--listen", "stdio://", "-c", "notify=[]",
            "--disable", "plugins", "--disable", "apps", "--disable", "hooks",
            "-c", "skills.bundled.enabled=false", "-c", "cloud.skills.enabled=false",
            "-c", "skills.include_instructions=false",
        ]).await?;
        client.isolated = true;
        Ok(client)
    }

    pub async fn connect(account: Option<uuid::Uuid>) -> Result<Self> {
        let fast_args: &[&str] = &[
            "app-server",
            "--listen",
            "stdio://",
            "-c",
            "notify=[]",
            "--disable",
            "plugins",
            "--disable",
            "apps",
        ];
        match Self::connect_with_args(account, fast_args).await {
            Ok(client) => Ok(client),
            Err(first_err) => {
                tracing::debug!(
                    "codex app-server fast flags failed ({first_err:#}); retrying plain stdio://"
                );
                Self::connect_with_args(account, &["app-server", "--listen", "stdio://"]).await
            }
        }
    }

    async fn connect_with_args(account: Option<uuid::Uuid>, args: &[&str]) -> Result<Self> {
        let cmd_name = command_for_provider(&ProviderKind::Codex);
        let exe = resolve_executable(cmd_name)
            .ok_or_else(|| anyhow!("CLI '{}' not found in PATH", cmd_name))?;
        let cwd = std::env::temp_dir().join("buadive-codex-cwd");
        let _ = std::fs::create_dir_all(&cwd);

        let mut cmd = spawn_cli_command(&exe, args);
        cmd.current_dir(&cwd)
            .env_clear()
            .envs(account_env(&ProviderKind::Codex, account)?)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW

        let child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn {} app-server", exe.display()))?;
        Self::connect_child(child, cwd).await
    }

    async fn connect_child(mut child: Child, cwd: PathBuf) -> Result<Self> {
        let stdin = Arc::new(Mutex::new(child.stdin.take().unwrap()));
        let stdout = child.stdout.take().unwrap();

        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let active_turn: Arc<Mutex<Option<ActiveTurn>>> = Arc::new(Mutex::new(None));
        let interrupted_turn: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let turn_done_notify = Arc::new(Notify::new());

        let pending_bg = Arc::clone(&pending);
        let active_bg = Arc::clone(&active_turn);
        let interrupted_bg = Arc::clone(&interrupted_turn);
        let notify_bg = Arc::clone(&turn_done_notify);
        let stdin_bg = Arc::clone(&stdin);

        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if !trimmed.starts_with('{') {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };

                // 1. Server -> client RPC request: immediately decline approvals / native tool calls
                //    so Codex never stalls or runs local shell commands.
                if let (Some(req_id), Some(method)) =
                    (msg.get("id"), msg.get("method").and_then(|m| m.as_str()))
                {
                    let reply = build_server_request_reply(req_id, method);
                    let mut guard = stdin_bg.lock().await;
                    let _ = guard.write_all(format!("{}\n", reply).as_bytes()).await;
                    let _ = guard.flush().await;
                    continue;
                }

                // 2. Response to one of our JSON-RPC requests
                if let Some(id) = msg.get("id").and_then(|v| v.as_u64()) {
                    if let Some(tx) = pending_bg.lock().await.remove(&id) {
                        if let Some(err) = msg.get("error") {
                            let emsg = err
                                .get("message")
                                .and_then(|m| m.as_str())
                                .unwrap_or("Codex app-server error")
                                .to_string();
                            let _ = tx.send(Err(anyhow!("{}", emsg)));
                        } else {
                            let _ = tx.send(Ok(msg.get("result").cloned().unwrap_or(Value::Null)));
                        }
                    }
                    continue;
                }

                // 3. Server notifications (streaming text, reasoning, turn lifecycle)
                let Some(method) = msg.get("method").and_then(|m| m.as_str()) else {
                    continue;
                };
                let params = msg.get("params").unwrap_or(&Value::Null);
                match method {
                    "turn/started" => {
                        let tid = params
                            .get("threadId")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let turn_id = params
                            .pointer("/turn/id")
                            .and_then(|v| v.as_str())
                            .map(str::to_string);
                        if let Some(turn_id) = turn_id {
                            let mut guard = active_bg.lock().await;
                            if let Some(active) = guard.as_mut() {
                                if active.thread_id == tid && active.turn_id.is_none() {
                                    active.turn_id = Some(turn_id);
                                }
                            }
                        }
                    }
                    "item/agentMessage/delta" => {
                        let tid = params
                            .get("threadId")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let delta = params.get("delta").and_then(|v| v.as_str()).unwrap_or("");
                        if !delta.is_empty() {
                            let guard = active_bg.lock().await;
                            if let Some(active) = guard.as_ref() {
                                if active.thread_id == tid {
                                    if !matches_turn(active.turn_id.as_deref(), params.get("turnId").and_then(Value::as_str)) {
                                        continue;
                                    }
                                    let _ = active.delta_tx.send(TurnDelta::Text(delta.to_string()));
                                }
                            }
                        }
                    }
                    "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
                        let tid = params
                            .get("threadId")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let delta = params.get("delta").and_then(|v| v.as_str()).unwrap_or("");
                        if !delta.is_empty() {
                            let guard = active_bg.lock().await;
                            if let Some(active) = guard.as_ref() {
                                if active.thread_id == tid {
                                    if !matches_turn(active.turn_id.as_deref(), params.get("turnId").and_then(Value::as_str)) {
                                        continue;
                                    }
                                    let _ =
                                        active.delta_tx.send(TurnDelta::Thought(delta.to_string()));
                                }
                            }
                        }
                    }
                    "item/started" => {
                        if params.pointer("/item/type").and_then(|v| v.as_str()) == Some("mcpToolCall") {
                            let tid = params.get("threadId").and_then(|v| v.as_str()).unwrap_or("");
                            if let Some(active) = active_bg.lock().await.as_mut() {
                                if active.thread_id == tid {
                                    active.uses_mcp = true;
                                }
                            }
                        }
                    }
                    "item/completed" => {
                        let tid = params
                            .get("threadId")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let item_type = params
                            .pointer("/item/type")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if item_type == "agentMessage" {
                            if let Some(txt) = params.pointer("/item/text").and_then(|v| v.as_str())
                            {
                                if !txt.is_empty() {
                                    let mut guard = active_bg.lock().await;
                                    if let Some(active) = guard.as_mut() {
                                        if active.thread_id == tid {
                                            if !matches_turn(active.turn_id.as_deref(), params.get("turnId").and_then(Value::as_str)) {
                                                continue;
                                            }
                                            active.fallback_text = txt.to_string();
                                        }
                                    }
                                }
                            }
                        }
                    }
                    "turn/completed" => {
                        let tid = params
                            .get("threadId")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let completed_turn_id = params.pointer("/turn/id").and_then(|v| v.as_str());
                        let status = params
                            .pointer("/turn/status")
                            .and_then(|v| v.as_str())
                            .unwrap_or("completed")
                            .to_string();
                        let error = params.pointer("/turn/error").and_then(|e| {
                            if e.is_null() {
                                None
                            } else {
                                e.get("message")
                                    .and_then(|m| m.as_str())
                                    .map(str::to_string)
                                    .or_else(|| Some(e.to_string()))
                            }
                        });
                        let finished = {
                            let mut guard = active_bg.lock().await;
                            let matches_active = guard.as_ref().is_some_and(|a| {
                                a.thread_id == tid && matches_turn(a.turn_id.as_deref(), completed_turn_id)
                            });
                            if matches_active {
                                guard.take()
                            } else {
                                None
                            }
                        };
                        if let Some(mut active) = finished {
                            if let Some(done_tx) = active.done_tx.take() {
                                let _ = done_tx.send(TurnDone {
                                    status,
                                    error,
                                    fallback_text: active.fallback_text,
                                });
                            }
                            notify_bg.notify_waiters();
                        } else {
                            let mut interrupted = interrupted_bg.lock().await;
                            if matches_turn(interrupted.as_deref(), completed_turn_id) {
                                *interrupted = None;
                                notify_bg.notify_waiters();
                            }
                        }
                    }
                    _ => {}
                }
            }

            // Fail any remaining waiters if app-server exited unexpectedly
            {
                let mut guard = pending_bg.lock().await;
                for (_, tx) in guard.drain() {
                    let _ = tx.send(Err(anyhow!("Codex app-server process exited")));
                }
            }
            if let Some(mut active) = active_bg.lock().await.take() {
                if let Some(done_tx) = active.done_tx.take() {
                    let _ = done_tx.send(TurnDone {
                        status: "failed".into(),
                        error: Some("Codex app-server exited before turn completed".into()),
                        fallback_text: active.fallback_text,
                    });
                }
                notify_bg.notify_waiters();
            }
        });

        let client = Self {
            isolated: false,
            prefer_ultrafast: std::env::var("BUADIVE_CODEX_ULTRAFAST").as_deref() == Ok("1"),
            cwd,
            stdin,
            pending,
            active_turn,
            interrupted_turn,
            turn_done_notify,
            next_id: AtomicU64::new(1),
            child: Arc::new(Mutex::new(Some(child))),
            active_thread_id: Arc::new(Mutex::new(None)),
            active_model: Arc::new(Mutex::new(String::new())),
            active_effort: Arc::new(Mutex::new(ReasoningEffort::Low)),
            active_system_prompt: Arc::new(Mutex::new(String::new())),
            standby_thread: Arc::new(Mutex::new(None)),
        };

        client
            .request(
                "initialize",
                json!({
                    "clientInfo": {
                        "name": "BUADive-Computer",
                        "version": "0.2.0"
                    }
                }),
                Duration::from_secs(12),
            )
            .await
            .context("Codex app-server initialize failed")?;

        Ok(client)
    }

    pub async fn is_alive(&self) -> bool {
        let mut guard = self.child.lock().await;
        if let Some(child) = guard.as_mut() {
            matches!(child.try_wait(), Ok(None))
        } else {
            false
        }
    }

    async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);

        let payload = json!({
            "id": id,
            "method": method,
            "params": params
        });
        {
            let mut guard = self.stdin.lock().await;
            if let Err(e) = guard.write_all(format!("{}\n", payload).as_bytes()).await {
                self.pending.lock().await.remove(&id);
                return Err(e.into());
            }
            if let Err(e) = guard.flush().await {
                self.pending.lock().await.remove(&id);
                return Err(e.into());
            }
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(anyhow!("Codex app-server waiter dropped for {}", method)),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                Err(anyhow!(
                    "Codex app-server '{}' timed out after {:?}",
                    method,
                    timeout
                ))
            }
        }
    }

    /// Pre-creates a standby `thread/start` while idle so Turn 1 has 0ms thread startup latency!
    pub async fn prewarm_session(
        &self,
        model: &str,
        effort: ReasoningEffort,
        system_prompt: &str,
    ) -> Result<()> {
        let clean_model = normalize_codex_model(model);
        let mut standby = self.standby_thread.lock().await;
        if let Some(ref existing) = *standby {
            if existing.model == clean_model
                && existing.effort == effort
                && existing.system_prompt == system_prompt
            {
                return Ok(());
            }
        }
        // On Linux, hold the guard through thread/start so an arriving turn joins
        // this preparation. Other platforms keep their existing lock lifetime.
        #[cfg(not(target_os = "linux"))]
        drop(standby);
        let tid = self.create_thread(&clean_model, system_prompt).await?;
        #[cfg(not(target_os = "linux"))]
        {
            standby = self.standby_thread.lock().await;
        }
        *standby = Some(StandbyThread {
            thread_id: tid,
            model: clean_model,
            effort,
            system_prompt: system_prompt.to_string(),
        });
        Ok(())
    }

    async fn create_thread(&self, model: &str, system_prompt: &str) -> Result<String> {
        let mut params = json!({
            "cwd": self.cwd.to_string_lossy(),
            "ephemeral": true,
            "approvalPolicy": "never",
            "sandbox": "read-only",
            "personality": "none",
            "baseInstructions": codex_base_instructions(system_prompt),
            "config": {
                "notify": [],
                "mcp_servers": {}
            }
        });
        if !model.is_empty() && model != "default" {
            params["model"] = json!(model);
        }
        if self.isolated {
            // Refresh at thread creation, including standby threads, so newly installed
            // extensions never slip into a reused app-server process.
            let timeout = Duration::from_secs(8);
            let (config, skills) = tokio::try_join!(
                self.request("config/read", json!({"cwd": self.cwd}), timeout),
                self.request("skills/list", json!({"cwds": [&self.cwd], "forceReload": true}), timeout)
            )?;
            params["config"] = isolated_thread_config(&config, &skills)?;
        }
        let resp = self
            .request("thread/start", params, Duration::from_secs(20))
            .await
            .context("Codex thread/start failed")?;
        let tid = resp
            .pointer("/thread/id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("Codex thread/start returned no thread.id"))?
            .to_string();
        Ok(tid)
    }

    /// Ends the running answer and keeps the conversation, so the next request still knows what the
    /// user was talking about. Never waits for Codex. Late events of the old turn are ignored.
    pub async fn cancel_active_turn(&self) {
        let detached = {
            // Hold the turn until its ID is noted, or its end could be reported in between.
            let mut active = self.active_turn.lock().await;
            let detached = active.take();
            if let Some(turn) = &detached {
                *self.interrupted_turn.lock().await = turn.turn_id.clone();
                if turn.turn_id.is_none() {
                    // Codex has not named the turn yet, so it cannot be interrupted.
                    *self.active_thread_id.lock().await = None;
                }
            }
            detached
        };
        self.turn_done_notify.notify_waiters();

        if let Some(active) = detached {
            if let Some(turn_id) = active.turn_id {
                let id = self.next_id.fetch_add(1, Ordering::SeqCst);
                let payload = json!({
                    "id": id,
                    "method": "turn/interrupt",
                    "params": { "threadId": active.thread_id, "turnId": turn_id }
                });
                let stdin = Arc::clone(&self.stdin);
                tokio::spawn(async move {
                    let _ = tokio::time::timeout(Duration::from_millis(250), async move {
                        let mut guard = stdin.lock().await;
                        let _ = guard.write_all(format!("{}\n", payload).as_bytes()).await;
                        let _ = guard.flush().await;
                    })
                    .await;
                });
            }
        }
    }

    /// Whether the next request continues a conversation with this model.
    pub async fn in_conversation(&self, model: &str) -> bool {
        self.active_thread_id.lock().await.is_some()
            && *self.active_model.lock().await == normalize_codex_model(model)
            && self.is_alive().await
    }

    pub async fn end_conversation(&self) {
        *self.active_thread_id.lock().await = None;
    }

    async fn is_idle(&self) -> bool {
        self.active_turn.lock().await.is_none() && self.interrupted_turn.lock().await.is_none()
    }

    async fn wait_for_inflight_drain(&self, max_wait: Duration) -> bool {
        let deadline = Instant::now() + max_wait;
        loop {
            if self.is_idle().await {
                return true;
            }
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let notified = self.turn_done_notify.notified();
            if self.is_idle().await {
                return true;
            }
            if tokio::time::timeout(rem, notified).await.is_err() {
                return self.is_idle().await;
            }
        }
    }

    pub async fn send_turn(
        &self,
        req: &TurnRequest,
        delta_tx: Option<mpsc::UnboundedSender<TurnDelta>>,
    ) -> Result<TurnResponse> {
        let started = Instant::now();
        let clean_model = normalize_codex_model(&req.model);

        let mut force_new_thread = req.new_session;
        if !force_new_thread && !self.is_idle().await {
            let drained = self.wait_for_inflight_drain(Duration::from_millis(750)).await;
            if !drained {
                tracing::info!("Previous Codex turn still draining after 750ms; rotating to fresh thread");
                force_new_thread = true;
            }
        }

        let mut attempts = 0usize;
        loop {
            attempts += 1;
            let model_changed = {
                let cur = self.active_model.lock().await;
                !cur.is_empty() && *cur != clean_model
            };
            let need_new =
                force_new_thread || model_changed || self.active_thread_id.lock().await.is_none();

            let (thread_id, inline_sys_override) = if need_new {
                let popped = {
                    let mut guard = self.standby_thread.lock().await;
                    if guard.as_ref().is_some_and(|st| {
                        st.model == clean_model && st.system_prompt == req.system_prompt
                    }) {
                        guard.take().map(|st| st.thread_id)
                    } else {
                        None
                    }
                };
                let tid = if let Some(ready_tid) = popped {
                    tracing::debug!(
                        "Using pre-warmed standby Codex thread {} (0ms setup!)",
                        ready_tid
                    );
                    ready_tid
                } else {
                    self.create_thread(&clean_model, &req.system_prompt).await?
                };
                *self.active_thread_id.lock().await = Some(tid.clone());
                *self.interrupted_turn.lock().await = None;
                *self.active_model.lock().await = clean_model.clone();
                *self.active_effort.lock().await = req.effort;
                *self.active_system_prompt.lock().await = req.system_prompt.clone();
                (tid, false)
            } else {
                let tid = self.active_thread_id.lock().await.clone().unwrap();
                *self.active_effort.lock().await = req.effort;
                // If mode instructions switched mid-task (e.g. PAINT_PLAN -> PAINT_REVIEW),
                // keep the warm KV-cached thread and prepend the new contract cleanly!
                let sys_changed = *self.active_system_prompt.lock().await != req.system_prompt;
                if sys_changed {
                    *self.active_system_prompt.lock().await = req.system_prompt.clone();
                }
                (tid, sys_changed && !req.system_prompt.is_empty())
            };

            let prompt_text = if inline_sys_override {
                format!("{}\n\n{}", req.system_prompt, req.prompt)
            } else {
                req.prompt.clone()
            };
            let input_items = build_turn_inputs(&prompt_text, &req.images);

            // Ask the same account's app-server, not a global or cached discovery result.
            // Older servers may not implement model/list; keep ordinary Fast in that case.
            let ultrafast = req.codex_fast
                && self.prefer_ultrafast
                && self
                    .request(
                        "model/list",
                        json!({"limit": 100, "includeHidden": false}),
                        Duration::from_secs(2),
                    )
                    .await
                    .is_ok_and(|list| supports_ultrafast(&list, &clean_model));

            let (local_tx, mut local_rx) = mpsc::unbounded_channel::<TurnDelta>();
            let (done_tx, done_rx) = oneshot::channel::<TurnDone>();
            {
                let mut guard = self.active_turn.lock().await;
                *guard = Some(ActiveTurn {
                    thread_id: thread_id.clone(),
                    uses_mcp: false,
                    turn_id: None,
                    delta_tx: local_tx,
                    fallback_text: String::new(),
                    done_tx: Some(done_tx),
                });
            }

            let delta_fwd = delta_tx.clone();
            let collector = tokio::spawn(async move {
                let mut text = String::new();
                let mut thoughts = String::new();
                while let Some(d) = local_rx.recv().await {
                    match &d {
                        TurnDelta::Thought(t) => thoughts.push_str(t),
                        TurnDelta::Text(t) => text.push_str(t),
                    }
                    if let Some(ref ext) = delta_fwd {
                        let _ = ext.send(d);
                    }
                }
                (text, thoughts)
            });

            let mut turn_params = json!({
                "threadId": thread_id,
                "effort": req.effort.as_str(),
                "summary": codex_reasoning_summary(req.effort),
                "input": input_items
            });
            if !clean_model.is_empty() && clean_model != "default" {
                turn_params["model"] = json!(clean_model);
            }
            apply_codex_fast(&mut turn_params, req.codex_fast, ultrafast);

            let start_res = self
                .request("turn/start", turn_params, Duration::from_secs(15))
                .await;

            match start_res {
                Ok(val) => {
                    if let Some(tid) = val.pointer("/turn/id").and_then(|v| v.as_str()) {
                        let mut guard = self.active_turn.lock().await;
                        if let Some(active) = guard.as_mut() {
                            if active.thread_id == thread_id {
                                active.turn_id = Some(tid.to_string());
                            }
                        }
                    }
                }
                Err(err) => {
                    self.active_turn.lock().await.take();
                    self.turn_done_notify.notify_waiters();
                    let _ = collector.await;
                    if attempts < 2 {
                        tracing::warn!(
                            "Codex turn/start failed on attempt 1 ({err:#}); rotating to fresh thread"
                        );
                        force_new_thread = true;
                        continue;
                    }
                    return Err(err);
                }
            }

            // The time before the first lookup counts as well, so there is no shorter limit for low effort.
            let mut done_rx = done_rx;
            let mut wait_res = tokio::time::timeout(TURN_TIMEOUT, &mut done_rx).await;
            let uses_mcp = self.active_turn.lock().await.as_ref()
                .is_some_and(|active| active.thread_id == thread_id && active.uses_mcp);
            if wait_res.is_err() && uses_mcp {
                wait_res = tokio::time::timeout(LOOKUP_TURN_TIMEOUT - TURN_TIMEOUT, &mut done_rx).await;
            }
            let done = match wait_res {
                Ok(Ok(d)) => d,
                Ok(Err(_)) => {
                    self.active_turn.lock().await.take();
                    let _ = collector.await;
                    return Err(anyhow!("Codex turn stream closed unexpectedly"));
                }
                Err(_) => {
                    self.cancel_active_turn().await;
                    self.active_turn.lock().await.take();
                    self.turn_done_notify.notify_waiters();
                    let _ = collector.await;
                    self.shutdown().await;
                    let limit = if uses_mcp { LOOKUP_TURN_TIMEOUT } else { TURN_TIMEOUT };
                    return Err(anyhow!("Codex took more than {} seconds to respond", limit.as_secs()));
                }
            };

            let (mut text, thoughts) = collector.await.unwrap_or_default();
            if text.trim().is_empty() && !done.fallback_text.trim().is_empty() {
                text = done.fallback_text;
            }

            // A failed/interrupted turn can still contain a syntactically valid
            // partial plan. Never treat its remaining steps as a completed batch.
            #[cfg(target_os = "linux")]
            if done.status != "completed" && !text.trim().is_empty() {
                return Err(anyhow!("Codex turn {}: {}", done.status,
                    done.error.as_deref().unwrap_or("incomplete response")));
            }

            if done.status == "failed" && text.trim().is_empty() {
                let emsg = done
                    .error
                    .unwrap_or_else(|| "Codex turn failed without output".into());
                if attempts < 2 && is_retryable_thread_error(&emsg) {
                    force_new_thread = true;
                    continue;
                }
                return Err(anyhow!("Codex turn failed: {emsg}"));
            }

            return Ok(TurnResponse {
                raw_text: text,
                thoughts,
                elapsed_ms: started.elapsed().as_millis() as u64,
            });
        }
    }

    pub async fn shutdown(&self) {
        if let Some(mut child) = self.child.lock().await.take() {
            let _ = child.kill().await;
        }
    }
}

fn supports_ultrafast(list: &Value, model: &str) -> bool {
    let Some(entries) = list["data"].as_array() else {
        return false;
    };
    entries
        .iter()
        .find(|entry| {
            // Match the model sent to Codex, using the same id fallback as discovery.
            entry
                .get("model")
                .or_else(|| entry.get("id"))
                .and_then(Value::as_str)
                == Some(model)
        })
        .and_then(|entry| entry["serviceTiers"].as_array())
        .is_some_and(|tiers| tiers.iter().any(|tier| tier["id"] == "ultrafast"))
}

fn apply_codex_fast(params: &mut Value, fast: bool, ultrafast: bool) {
    // A thread-level serviceTier would leak into later turns on reuse.
    if fast {
        params["serviceTierForTurn"] = json!(if ultrafast { "ultrafast" } else { "priority" });
    }
}

fn normalize_codex_model(model: &str) -> String {
    let trimmed = model.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("default") {
        "gpt-6-luna".to_string()
    } else {
        trimmed.to_string()
    }
}

fn codex_reasoning_summary(effort: ReasoningEffort) -> &'static str {
    match effort {
        ReasoningEffort::None | ReasoningEffort::Low => "none",
        ReasoningEffort::Medium | ReasoningEffort::High | ReasoningEffort::XHigh => "concise",
    }
}

fn codex_base_instructions(system_prompt: &str) -> String {
    let contract = format!("Produce ONLY one raw JSON object for the external BUA Dive {} desktop runner. BUA Dive executes all desktop actions after you respond. Never invoke built-in shell, file, or patch tools. MCP tools from the user's Codex configuration are allowed only to look something up without using the screen, including asking an assistant chat that the user's instructions name. Never use them to change anything else. Write no text before or between those calls.", buadive_core::paths::OS);
    if system_prompt.trim().is_empty() {
        contract
    } else {
        format!("{contract}\n\n{system_prompt}")
    }
}

fn build_turn_inputs(prompt_text: &str, images: &[ChatImage]) -> Vec<Value> {
    let mut items = Vec::with_capacity(images.len() + 1);
    for img in images {
        let detail = if img.base64_data.len() <= 24_000 {
            "low"
        } else {
            "high"
        };
        items.push(json!({
            "type": "image",
            "url": format!("data:{};base64,{}", img.mime_type, img.base64_data),
            "detail": detail
        }));
    }
    items.push(json!({
        "type": "text",
        "text": prompt_text
    }));
    items
}

fn build_server_request_reply(req_id: &Value, method: &str) -> Value {
    match method {
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
            json!({ "id": req_id, "result": { "decision": "decline" } })
        }
        "execCommandApproval" | "applyPatchApproval" => {
            json!({ "id": req_id, "result": { "decision": "denied" } })
        }
        "item/permissions/requestApproval" => {
            json!({ "id": req_id, "result": { "permissions": {} } })
        }
        "mcpServer/elicitation/request" => {
            json!({ "id": req_id, "result": { "action": "decline" } })
        }
        "item/tool/call" => {
            json!({
                "id": req_id,
                "result": {
                    "contentItems": [{
                        "type": "input_text",
                        "text": "Built-in CLI tools are disabled. Return ONLY one raw JSON object for BUA Dive."
                    }],
                    "success": false
                }
            })
        }
        _ => json!({
            "id": req_id,
            "error": {
                "code": -32601,
                "message": "Unsupported server request in BUA Dive desktop planner"
            }
        }),
    }
}

fn is_retryable_thread_error(msg: &str) -> bool {
    let low = msg.to_ascii_lowercase();
    low.contains("in progress")
        || low.contains("busy")
        || low.contains("interrupted")
        || low.contains("thread not found")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ultrafast_requires_an_explicit_tier_id_on_the_matching_model() {
        let supports = |entry: Value| supports_ultrafast(&json!({"data": [entry]}), "chosen");
        assert!(supports(json!({"id":"chosen", "serviceTiers":[{"id":"ultrafast"}]})));
        assert!(!supports(json!({"model":"chosen"})));
        assert!(!supports(json!({"model":"chosen", "serviceTiers":["ultrafast"]})));
        assert!(!supports(json!({"model":"chosen", "serviceTiers":[{"name":"ultrafast"}]})));
        assert!(!supports(json!({
            "model":"other", "id":"chosen", "serviceTiers":[{"id":"ultrafast"}]
        })));
    }

    #[tokio::test]
    async fn ultrafast_checks_the_selected_model_on_each_fast_turn() -> Result<()> {
        let server = r#"
# not Bend: stdio fixture follows the existing Python CLI mock pattern.
import json, sys
lists = 0
for line in sys.stdin:
    msg = json.loads(line)
    method, params = msg['method'], msg['params']
    reply = {'id': msg['id'], 'result': {}}
    if method == 'thread/start':
        assert 'serviceTier' not in params and 'serviceTierForTurn' not in params
        reply['result'] = {'thread': {'id': 'warm'}}
    elif method == 'model/list':
        lists += 1
        tiers = [{'id': 'ultrafast'}]
        if lists == 3:
            reply = {'id': msg['id'], 'error': {'message': 'Method not found'}}
        else:
            reply['result'] = {'data': [
                {'model': 'other', 'serviceTiers': tiers},
                {'model': 'chosen', 'serviceTiers': tiers if lists == 1 else [{'id': 'priority'}]}
            ]}
    elif method == 'turn/start':
        turn = {'id': str(msg['id']), 'status': 'completed'}
        reply['result'] = {'turn': turn}
    else:
        assert method == 'initialize'
    print(json.dumps(reply), flush=True)
    if method == 'turn/start':
        print(json.dumps({"method": "turn/started", "params": {"threadId": "warm", "turn": {"id": turn["id"]}}}))
        text = json.dumps([lists, params])
        item = {'type': 'agentMessage', 'text': text}
        print(json.dumps({'method': 'item/completed', 'params': {'threadId': 'warm', 'turnId': turn['id'], 'item': item}}))
        print(json.dumps({'method': 'turn/completed', 'params': {'threadId': 'warm', 'turn': turn}}), flush=True)
"#;
        let child = tokio::process::Command::new(if cfg!(windows) { "python" } else { "python3" })
            .args(["-I", "-c", server])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut client = WarmCodexClient::connect_child(child, std::env::temp_dir()).await?;
        // Vary the launch preference without mutating the test process environment.
        for (opt_in, fast, lists, tier) in [
            (false, true, 0, Some("priority")),
            (true, true, 1, Some("ultrafast")),
            (true, false, 1, None),
            (true, true, 2, Some("priority")),
            (true, true, 3, Some("priority")),
        ] {
            client.prefer_ultrafast = opt_in;
            let req = TurnRequest {
                system_prompt: String::new(),
                prompt: "test".into(),
                images: vec![],
                model: " chosen ".into(),
                effort: ReasoningEffort::High,
                codex_fast: fast,
                new_session: false,
            };
            let response = client.send_turn(&req, None).await?;
            let (calls, params): (usize, Value) = serde_json::from_str(&response.raw_text)?;
            assert_eq!(params.get("serviceTierForTurn"), tier.map(Value::from).as_ref());
            assert_eq!(calls, lists);
            assert!(params.get("serviceTier").is_none());
            assert_eq!(params["model"], "chosen");
            assert_eq!(params["effort"], "high");
        }
        client.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn an_interrupted_conversation_goes_on() -> Result<()> {
        let server = r#"
import json, sys, threading
threads, ended = 0, False
def say(o): print(json.dumps(o), flush=True)
def note(method, turn, **more): say({'method': method, 'params': {'threadId': 't1', 'turnId': turn, **more}})
def end():
    global ended
    ended = True
    say({'method': 'turn/completed', 'params': {'threadId': 't1', 'turn': {'id': 'first', 'status': 'interrupted'}}})
for line in sys.stdin:
    msg = json.loads(line)
    method = msg['method']
    if method == 'thread/start':
        threads += 1
        say({'id': msg['id'], 'result': {'thread': {'id': 't%d' % threads}}})
    elif method == 'turn/interrupt':
        assert msg['params'] == {'threadId': 't1', 'turnId': 'first'}
        say({'id': msg['id'], 'result': {}})
        threading.Timer(0.2, end).start()
    elif method == 'turn/start':
        turn = 'second' if ended else 'first'
        say({'id': msg['id'], 'result': {'turn': {'id': turn}}})
        say({'method': 'turn/started', 'params': {'threadId': 't1', 'turn': {'id': turn}}})
        note('item/agentMessage/delta', 'first', delta='old')
        if ended:
            note('item/agentMessage/delta', 'second', delta=msg['params']['threadId'])
            say({'method': 'turn/completed', 'params': {'threadId': 't1', 'turn': {'id': 'second', 'status': 'completed'}}})
    else:
        say({'id': msg['id'], 'result': {}})
"#;
        let child = tokio::process::Command::new(if cfg!(windows) { "python" } else { "python3" })
            .args(["-I", "-c", server])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let client = Arc::new(WarmCodexClient::connect_child(child, std::env::temp_dir()).await?);
        let request = |new_session| TurnRequest {
            system_prompt: String::new(),
            prompt: "test".into(),
            images: vec![],
            model: "chosen".into(),
            effort: ReasoningEffort::Low,
            codex_fast: false,
            new_session,
        };
        assert!(!client.in_conversation("chosen").await);

        let (tx, mut rx) = mpsc::unbounded_channel();
        let (running, first) = (Arc::clone(&client), request(true));
        let turn = tokio::spawn(async move { running.send_turn(&first, Some(tx)).await });
        assert!(matches!(rx.recv().await, Some(TurnDelta::Text(t)) if t == "old"));
        turn.abort();
        client.cancel_active_turn().await;
        assert!(client.in_conversation("chosen").await);
        assert!(!client.in_conversation("another").await);

        // Waits for the end of the first turn, stays in its thread and drops its late text.
        let answer = client.send_turn(&request(false), None).await?;
        assert_eq!(answer.raw_text, "t1");

        client.end_conversation().await;
        assert!(!client.in_conversation("chosen").await);
        client.shutdown().await;
        Ok(())
    }

    #[test]
    fn fast_is_scoped_to_one_turn_and_preserves_reasoning() {
        for fast in [true, false] {
            let mut params = json!({"effort":"high", "model":"model"});
            apply_codex_fast(&mut params, fast, false);
            assert_eq!(params["effort"], "high");
            assert_eq!(params["model"], "model");
            assert!(params.get("serviceTier").is_none());
            assert_eq!(params.get("serviceTierForTurn"), fast.then(|| json!("priority")).as_ref());
        }
    }

    #[test]
    fn builds_compact_base_instructions_and_image_detail_tiers() {
        let base = codex_base_instructions("SYS");
        assert!(base.contains("Never invoke built-in shell"));
        assert!(base.ends_with("SYS"));

        let small_img = ChatImage {
            mime_type: "image/jpeg".into(),
            base64_data: "A".repeat(12_000),
        };
        let big_img = ChatImage {
            mime_type: "image/jpeg".into(),
            base64_data: "B".repeat(36_000),
        };
        let items = build_turn_inputs("Click Send", &[small_img, big_img]);
        assert_eq!(items.len(), 3);
        assert_eq!(items[0]["type"], "image");
        assert_eq!(items[0]["detail"], "low");
        assert_eq!(items[1]["detail"], "high");
        assert_eq!(items[2]["type"], "text");
        assert_eq!(items[2]["text"], "Click Send");
    }

    #[test]
    fn disables_reasoning_summary_on_low_for_min_latency_and_declines_approvals() {
        assert_eq!(codex_reasoning_summary(ReasoningEffort::None), "none");
        assert_eq!(codex_reasoning_summary(ReasoningEffort::Low), "none");
        assert_eq!(codex_reasoning_summary(ReasoningEffort::Medium), "concise");

        let reply = build_server_request_reply(&json!(7), "item/commandExecution/requestApproval");
        assert_eq!(reply["id"], 7);
        assert_eq!(reply["result"]["decision"], "decline");
    }
}

#[cfg(test)]
#[test]
fn isolated_thread_disables_each_inherited_server_and_skill_without_forwarding_secrets() {
    let servers = json!({"config": {"mcp_servers": {
        "demo": {"command": "private", "env": {"TOKEN": "secret"}},
        "other": {"url": "private"}
    }}});
    let skills = json!({"data": [{"skills": [
        {"path": "/home/demo/.agents/skills/a/SKILL.md"},
        {"path": "/profile/skills/b/SKILL.md", "enabled": false}
    ]}]});
    let cfg = isolated_thread_config(&servers, &skills).unwrap();
    assert_eq!(cfg["mcp_servers"], json!({"demo":{"enabled":false},"other":{"enabled":false}}));
    assert!(!cfg.to_string().contains("secret"));
    assert_eq!(cfg["skills.config"].as_array().unwrap().len(), 2);
    assert_eq!(cfg["skills.config"][0]["enabled"], false);
    assert_eq!(cfg["skills.include_instructions"], false);
    assert_eq!(cfg["features.hooks"], false);
    assert!(isolated_thread_config(&json!({}), &skills).is_err());
    assert!(isolated_thread_config(&servers, &json!({"data": []})).is_err());
    assert!(isolated_thread_config(&servers, &json!({"data":[{"skills":[{}]}]})).is_err());
}
