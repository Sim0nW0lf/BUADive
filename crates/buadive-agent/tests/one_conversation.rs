//! Interrupting, stopping and asking again must not start a new Codex conversation, or everything the
//! user said before is gone. A script stands in for the Codex app-server.
#![cfg(unix)]
use buadive_agent::{AgentHarness, ToolExecutor};
use buadive_core::{AppConfig, ProviderKind, SteerEvent, SteeringHub, TraceStore};
use buadive_cursor::AppCatalog;
use buadive_providers::ProviderEngine;
use buadive_uia::UiaEngine;
use serde_json::Value;
use std::{os::unix::fs::PermissionsExt, path::Path, time::Duration};

/// Answers every request, except that the first and the third item stay unanswered once.
const CODEX: &str = r#"#!/usr/bin/env python3
import json, os, sys
log = open(os.path.join(os.path.dirname(os.path.abspath(__file__)), 'log'), 'a')
threads, turns, open_items = 0, 0, ['first', 'third']
def say(o): print(json.dumps(o), flush=True)
for line in sys.stdin:
    msg = json.loads(line)
    method, params = msg['method'], msg.get('params') or {}
    if method == 'thread/start':
        threads += 1
        say({'id': msg['id'], 'result': {'thread': {'id': 't%d' % threads}}})
    elif method == 'turn/interrupt':
        say({'id': msg['id'], 'result': {}})
        say({'method': 'turn/completed', 'params': {'threadId': params['threadId'], 'turn': {'id': params['turnId'], 'status': 'interrupted'}}})
    elif method == 'turn/start':
        turns += 1
        thread, turn = params['threadId'], {'id': 'turn%d' % turns, 'status': 'completed'}
        prompt = params['input'][-1]['text']
        say({'id': msg['id'], 'result': {'turn': turn}})
        say({'method': 'turn/started', 'params': {'threadId': thread, 'turn': turn}})
        log.write(json.dumps([thread, prompt]) + '\n')
        log.flush()
        item = next((i for i in open_items if 'GOAL: Check the %s item' % i in prompt), None)
        if item:
            open_items.remove(item)
            continue
        text = json.dumps({'done': 'READY' if 'Connection check' in prompt else 'Item checked'})
        say({'method': 'item/completed', 'params': {'threadId': thread, 'turnId': turn['id'], 'item': {'type': 'agentMessage', 'text': text}}})
        say({'method': 'turn/completed', 'params': {'threadId': thread, 'turn': turn}})
    elif 'id' in msg:
        say({'id': msg['id'], 'result': {}})
"#;

fn event(n: u64, goal: &str) -> SteerEvent {
    SteerEvent::voice_final(goal, goal.split_whitespace().count()).in_session(1).in_utterance(n)
}

/// Thread and prompt of every request for an item.
fn requests(log: &Path) -> Vec<(String, String)> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .map(|r| (r[0].as_str().unwrap().to_string(), r[1].as_str().unwrap().to_string()))
        .filter(|(_, prompt)| prompt.contains("GOAL: Check the"))
        .collect()
}

async fn asked(log: &Path, goal: &str) {
    while !requests(log).iter().any(|(_, prompt)| prompt.contains(&format!("GOAL: {goal}"))) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn interrupting_and_stopping_keep_the_conversation() {
    let dir = std::env::temp_dir().join(format!("buadive-codex-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (codex, log) = (dir.join("codex"), dir.join("log"));
    std::fs::write(&codex, CODEX).unwrap();
    std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap_or_default();
    // The only test in this program, so nothing else reads the environment.
    unsafe { std::env::set_var("PATH", format!("{}:{path}", dir.display())) };

    let hub = SteeringHub::new();
    let mut rx = hub.subscribe();
    let harness = AgentHarness::new(
        ProviderEngine::new(),
        ToolExecutor::new(UiaEngine::start().unwrap(), None, AppCatalog::default()),
        TraceStore::new(),
        hub.clone(),
    );
    let mut cfg = AppConfig::default();
    cfg.provider = ProviderKind::Codex;
    cfg.model = "chosen".into();
    cfg.animate_cursor = false;
    cfg.network_health_monitoring = false;
    let limit = Duration::from_secs(20);

    // An invalid window keeps the test from reading the real desktop.
    let run = harness.run_with_events(event(1, "Check the first item"), cfg.clone(), Some(-1), None, &mut rx);
    let detour = async {
        asked(&log, "Check the first item").await;
        hub.send(event(2, "Check the second item"));
        std::future::pending::<()>().await
    };
    let outcome = tokio::time::timeout(limit, async { tokio::select! { r = run => r, _ = detour => unreachable!() } })
        .await.unwrap().unwrap();
    assert!(outcome.success, "{}", outcome.summary);

    let run = harness.run_with_events(event(3, "Check the third item"), cfg.clone(), Some(-1), Some(&outcome), &mut rx);
    let stop = async {
        asked(&log, "Check the third item").await;
        hub.request_cancel();
        std::future::pending::<()>().await
    };
    let stopped = tokio::time::timeout(limit, async { tokio::select! { r = run => r, _ = stop => unreachable!() } })
        .await.unwrap().unwrap();
    assert!(!stopped.success);
    tokio::time::sleep(Duration::from_millis(200)).await;

    let run = harness.run_with_events(event(4, "Check the fourth item"), cfg, Some(-1), Some(&stopped), &mut rx);
    let last = tokio::time::timeout(limit, run).await.unwrap().unwrap();
    assert!(last.success, "{}", last.summary);

    let requests = requests(&log);
    std::fs::remove_dir_all(&dir).unwrap();
    let threads: Vec<_> = requests.iter().map(|(thread, _)| thread.as_str()).collect();
    assert!(requests.len() >= 4 && threads.iter().all(|t| *t == threads[0]), "{requests:#?}");
    let (_, fourth) = requests.last().unwrap();
    assert!(fourth.contains("Check the fourth item") && fourth.contains("[STOPPED]"), "{fourth}");
}
