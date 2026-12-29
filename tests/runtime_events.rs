//! Runtime stream parsing, frame splitting, and process outcome precedence.

use serde_json::{Value, json};
use vali::runtime::RuntimeEventKind;
use vali::runtime::pi::PiNormalizer;
use vali::runtime::process::{
    FrameBuffer, MAX_FRAME_BYTES, Normalizer, Parser, ProcessResult, ProcessSpec, build_normalizer,
    run_process,
};

fn parse_lines(
    parser: Parser,
    lines: &[String],
) -> (
    Box<dyn vali::runtime::process::Normalizer>,
    Vec<RuntimeEventKind>,
) {
    let mut norm = build_normalizer(parser);
    let mut events = Vec::new();
    for line in lines {
        norm.line(line, &mut |k| events.push(k));
    }
    norm.finish(&mut |k| events.push(k));
    (norm, events)
}

fn js(v: Value) -> String {
    v.to_string()
}

#[test]
fn pi_fixture_message_end_is_authoritative_and_session_tracked() {
    let lines = vec![
        js(json!({"type": "session", "id": "pi-sess-123"})),
        js(
            json!({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "delta": "Draft answer"}}),
        ),
        js(json!({"type": "message_end", "message": {
            "role": "assistant",
            "content": [{"type": "text", "text": "Final authoritative answer"}]
        }})),
        js(
            json!({"type": "tool_execution_start", "toolCallId": "t1", "toolName": "read", "args": {"path": "a.rs"}}),
        ),
        js(
            json!({"type": "tool_execution_end", "toolCallId": "t1", "toolName": "read", "result": "ok", "isError": false}),
        ),
        js(
            json!({"type": "auto_retry_start", "attempt": 1, "maxAttempts": 3, "delayMs": 100, "errorMessage": "retrying"}),
        ),
        js(json!({"type": "auto_retry_end", "success": true})),
        js(json!({"type": "notice", "message": "some notice"})),
    ];
    let (norm, events) = parse_lines(Parser::Pi, &lines);
    assert_eq!(
        norm.answer(),
        "Final authoritative answer",
        "message_end must override delta buffer"
    );
    assert_eq!(norm.session_id().as_deref(), Some("pi-sess-123"));
    assert!(norm.refusal().is_none());
    assert!(
        events
            .iter()
            .any(|e| matches!(e, RuntimeEventKind::ToolStarted { name, .. } if name == "read"))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, RuntimeEventKind::ToolFinished { is_error, .. } if !*is_error))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, RuntimeEventKind::Diagnostic { .. }))
    );
}

#[test]
fn pi_structured_refusals_and_omp_headless_ask() {
    // OMP stopReason "refusal" via OMP parser.
    let omp_lines = vec![js(json!({
        "type": "message_end",
        "message": {"role": "assistant", "stopReason": "refusal", "content": []}
    }))];
    let (norm, _) = parse_lines(Parser::Omp, &omp_lines);
    assert!(
        norm.refusal().is_some(),
        "stopReason refusal must be structured refusal"
    );
    assert!(norm.refusal().unwrap().to_lowercase().contains("refus"));

    // Headless `ask` tool on OMP is a refusal.
    let ask_lines = vec![js(json!({
        "type": "tool_execution_start", "toolCallId": "ask-1", "toolName": "ask", "args": {"question": "Proceed?"}
    }))];
    let mut omp_norm = PiNormalizer::omp();
    let mut out = Vec::new();
    for l in &ask_lines {
        omp_norm.line(l, &mut |k| out.push(k));
    }
    assert!(
        omp_norm.refusal().is_some(),
        "OMP headless ask tool must surface as refusal"
    );
    assert!(
        out.iter()
            .any(|e| matches!(e, RuntimeEventKind::ApprovalRequired { .. }))
    );

    // Pi mode also maps OMP-style refusal stopReason (nonzero exit handled via into_outcome).
    let (pi_norm, _) = parse_lines(Parser::Pi, &omp_lines);
    assert!(pi_norm.refusal().is_some());
}

#[test]
fn opencode_fixture_normalizes_text_tools_and_errors() {
    let lines = vec![
        js(json!({"type": "step_start", "sessionID": "oc-session-9", "part": {"id": "s1"}})),
        js(
            json!({"type": "text", "sessionID": "oc-session-9", "part": {"id": "p1", "type": "text", "text": "Hello from OpenCode"}}),
        ),
        js(
            json!({"type": "tool_use", "sessionID": "oc-session-9", "part": {
                "id": "tool-1", "type": "tool", "tool": "bash",
                "state": {"status": "completed", "input": {"command": "ls"}, "output": "a.txt"}
            }}),
        ),
        js(json!({"type": "step_finish", "sessionID": "oc-session-9", "part": {"reason": "stop"}})),
    ];
    let (norm, events) = parse_lines(Parser::OpenCode, &lines);
    assert_eq!(norm.answer(), "Hello from OpenCode");
    assert_eq!(norm.session_id().as_deref(), Some("oc-session-9"));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, RuntimeEventKind::ToolStarted { name, .. } if name == "bash"))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, RuntimeEventKind::ToolFinished { is_error, .. } if !*is_error))
    );

    // Permission denial error event -> structured refusal.
    let denied = vec![js(json!({
        "type": "error", "sessionID": "oc-session-9",
        "error": {"name": "PermissionDeniedError", "data": {"message": "tool bash is not permitted"}}
    }))];
    let (norm2, _) = parse_lines(Parser::OpenCode, &denied);
    assert!(
        norm2.refusal().is_some(),
        "permission error must map to refusal"
    );

    // OpenCode 2.x style error objects use `type` rather than `name` (and may nest under `data`).
    for payload in [
        json!({"type": "error", "error": {"type": "permission.rejected", "message": "denied"}}),
        json!({"type": "error", "error": {"type": "provider.auth", "data": {"type": "permission.denied", "message": "denied"}}}),
    ] {
        let (n, _) = parse_lines(Parser::OpenCode, &[js(payload)]);
        assert!(
            n.refusal().is_some(),
            "error.type permission refusal recognized"
        );
    }

    // Malformed JSON and unknown event types emit diagnostics, never panic or fail.
    let mixed = vec![
        "{ not json".to_string(),
        js(json!({"type": "future_event", "foo": 1})),
    ];
    let (norm3, ev3) = parse_lines(Parser::OpenCode, &mixed);
    assert!(norm3.refusal().is_none());
    assert!(norm3.answer().is_empty());
    assert!(
        ev3.iter()
            .any(|e| matches!(e, RuntimeEventKind::Diagnostic { .. }))
    );
}

#[test]
fn vibe_fixture_extracts_answer_tools_and_denials() {
    let lines = vec![
        js(
            json!({"type": "message", "role": "assistant", "content": [{"type": "text", "text": "Vibe answer here"}]}),
        ),
        js(
            json!({"type": "effect", "id": "e1", "detail": {"toolName": "bash", "input": {"cmd": "ls"}}, "state": {"status": "completed", "output": "ok"}}),
        ),
    ];
    let (norm, events) = parse_lines(Parser::Vibe, &lines);
    assert!(norm.answer().contains("Vibe answer here"));
    assert!(!events.is_empty());

    // Denial markers produce refusal.
    for denial in [
        json!({"type": "effect", "id": "d1", "detail": {"toolName": "bash"}, "state": {"status": "denied", "decision": "deny", "error": "permission denied by user"}}),
        json!({"type": "effect", "id": "d2", "detail": {"toolName": "write_file"}, "state": {"status": "error", "decision": "rejected", "error": {"message": "permission denied"}}}),
    ] {
        let (n, _) = parse_lines(Parser::Vibe, &[js(denial)]);
        assert!(
            n.refusal().is_some(),
            "Vibe denial must be recognized as refusal"
        );
    }
}

#[test]
fn custom_normalizer_distinguishes_structured_from_raw_stdout() {
    // Plain non-JSON output is preserved as raw stdout, trailing CR/LF trimmed.
    let raw = vec!["hello".to_string(), "world".to_string()];
    let (n, _) = parse_lines(Parser::Custom, &raw);
    assert_eq!(n.answer(), "hello\nworld");

    // All non-empty lines valid JSON objects with known `type` -> structured.
    let structured = vec![
        js(json!({"type": "text", "part": {"text": "line-a "}})),
        String::new(),
        js(json!({"type": "text", "part": {"text": "line-b"}})),
    ];
    let (n2, _) = parse_lines(Parser::Custom, &structured);
    assert!(
        !n2.answer().contains("\"type\""),
        "structured output is normalized, not raw JSON"
    );

    // Mixed known type + unknown type -> raw stdout, not silently half-parsed.
    let mixed = vec![
        js(json!({"type": "text", "part": {"text": "a"}})),
        js(json!({"type": "completely_unknown_xyz"})),
    ];
    let (n3, _) = parse_lines(Parser::Custom, &mixed);
    assert!(
        n3.answer().contains("\"completely_unknown_xyz\""),
        "mixed output falls back to raw stdout"
    );
}

#[test]
fn frame_buffer_crlf_split_utf8_u2028_and_overlong_overflow() {
    // CRLF splits on LF only and strips CR.
    let mut fb = FrameBuffer::new();
    let (lines, over) = fb.feed(b"{\"a\":1}\r\n{\"b\":2}\r\n");
    assert_eq!(over, 0);
    assert_eq!(
        lines,
        vec!["{\"a\":1}".to_string(), "{\"b\":2}".to_string()]
    );

    // Split UTF-8 across chunk boundaries (emoji 4 bytes split 1+3).
    let emoji_line = "{\"msg\":\"🚀\"}\n".as_bytes().to_vec();
    let pos = emoji_line.iter().position(|b| *b == 0xF0).unwrap();
    let mut fb2 = FrameBuffer::new();
    let (l1, _) = fb2.feed(&emoji_line[..pos + 1]);
    assert!(l1.is_empty(), "partial line must not emit");
    let (l2, _) = fb2.feed(&emoji_line[pos + 1..]);
    assert_eq!(l2, vec!["{\"msg\":\"🚀\"}".to_string()]);

    // U+2028 inside JSON stays in the same frame (LF-only splitting).
    let u2028_line = "{\"text\":\"line one\u{2028}line two\"}\n";
    let mut fb3 = FrameBuffer::new();
    let (l3, o3) = fb3.feed(u2028_line.as_bytes());
    assert_eq!(o3, 0);
    assert_eq!(l3.len(), 1);
    assert!(l3[0].contains('\u{2028}'));

    // Overlong frame > 1 MiB -> overflow diagnostic and parsing continues after LF.
    let mut fb4 = FrameBuffer::new();
    let mut big = vec![b'x'; MAX_FRAME_BYTES + 4096];
    big.push(b'\n');
    let (big_lines, big_over) = fb4.feed(&big);
    assert!(big_lines.is_empty(), "overlong frame discarded");
    assert_eq!(big_over, 1, "overflow counted once per overlong frame");

    let (after, over_after) = fb4.feed(b"{\"ok\":true}\n");
    assert_eq!(over_after, 0);
    assert_eq!(after, vec!["{\"ok\":true}".to_string()]);

    // Unterminated final frame is flushed by finish().
    let mut fbf = FrameBuffer::new();
    assert!(fbf.feed(b"no trailing newline").0.is_empty());
    assert_eq!(fbf.finish().0, vec!["no trailing newline".to_string()]);

    // Non-UTF-8 bytes inside a frame produce a diagnostic without losing subsequent lines.
    let mut fb5 = FrameBuffer::new();
    let (l5, over5) = fb5.feed(b"\xff\xfe\n{\"next\":1}\n");
    assert_eq!(over5, 0);
    assert_eq!(
        l5.len(),
        2,
        "invalid UTF-8 line still returned (lossy) or signaled"
    );
}

#[test]
fn process_result_outcome_precedence() {
    // Refusal beats nonzero exit.
    let r = ProcessResult {
        answer: "partial".into(),
        session_id: None,
        refusal: Some("policy refusal".into()),
        exit_code: Some(2),
        stderr_tail: "boom".into(),
        cancelled: false,
        timed_out: false,
    };
    let o = r.into_outcome(1800).unwrap();
    assert_eq!(o.refusal.as_deref(), Some("policy refusal"));

    // Cancel beats timeout and nonzero.
    let c = ProcessResult {
        answer: "partial".into(),
        session_id: None,
        refusal: None,
        exit_code: Some(143),
        stderr_tail: String::new(),
        cancelled: true,
        timed_out: true,
    };
    assert!(c.into_outcome(1800).is_ok());

    // Timeout produces exact message.
    let t = ProcessResult {
        answer: String::new(),
        session_id: None,
        refusal: None,
        exit_code: None,
        stderr_tail: String::new(),
        cancelled: false,
        timed_out: true,
    };
    let err = t.into_outcome(42).unwrap_err();
    assert_eq!(err.to_string(), "run timed out after 42 seconds");

    // Nonzero exit includes exit code and stderr tail.
    let n = ProcessResult {
        answer: "some answer".into(),
        session_id: None,
        refusal: None,
        exit_code: Some(7),
        stderr_tail: "fatal stderr details".into(),
        cancelled: false,
        timed_out: false,
    };
    let e2 = n.into_outcome(1800).unwrap_err().to_string();
    assert!(
        e2.contains("7") && e2.contains("fatal stderr details"),
        "{e2}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_process_captures_events_and_nonzero_exit_status() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("fail.sh");
    let line1 = js(json!({"type": "session", "id": "sess-x"}));
    let line2 = js(
        json!({"type": "message_end", "message": {"role": "assistant", "content": [{"type": "text", "text": "answer before fail"}]}}),
    );
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf '%s\\n' '{}'\nprintf '%s\\n' '{}'\necho 'some stderr' >&2\nexit 3\n",
            line1, line2
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    let spec = ProcessSpec::new(&script, dir.path(), Parser::Pi);
    let cancel = tokio::sync::watch::channel(false).1;
    let (tx, _rx) = tokio::sync::mpsc::channel(64);
    let res = run_process(&spec, dir.path(), "sys", None, tx, cancel)
        .await
        .unwrap();
    assert_eq!(res.exit_code, Some(3));
    assert!(res.stderr_tail.contains("some stderr"));
    assert_eq!(res.answer, "answer before fail");
    assert_eq!(res.session_id.as_deref(), Some("sess-x"));
    assert!(res.into_outcome(1800).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_process_overlong_frame_emits_diagnostic_and_continues_parsing() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("big.sh");
    let ok_line = serde_json::json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"after overflow"}]}});
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nhead -c 1100000 /dev/zero | tr '\\0' 'x'\nprintf '\\n'\nprintf '%s\\n' '{}'\n",
            ok_line
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let spec = ProcessSpec::new(&script, dir.path(), Parser::Pi);
    let cancel = tokio::sync::watch::channel(false).1;
    let (tx, mut rx) = tokio::sync::mpsc::channel(256);
    let res = run_process(&spec, dir.path(), "sys", None, tx, cancel)
        .await
        .unwrap();
    let mut saw_diag = false;
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev.kind, RuntimeEventKind::Diagnostic { .. }) {
            saw_diag = true;
        }
    }
    assert!(saw_diag, "overlong >1 MiB frame emitted a diagnostic");
    assert_eq!(
        res.answer, "after overflow",
        "parsing continued after overlong frame"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_process_uses_json_error_event_message_when_stderr_empty_and_keeps_custom_blank_lines()
{
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("err.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\nprintf '%s\\n' '{\"type\":\"error\",\"error\":{\"type\":\"provider.auth\",\"message\":\"User not found.\"}}'\nexit 1\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let spec = ProcessSpec::new(&script, dir.path(), Parser::OpenCode);
    let cancel = tokio::sync::watch::channel(false).1;
    let (tx, _rx) = tokio::sync::mpsc::channel(64);
    let res = run_process(&spec, dir.path(), "sys", None, tx, cancel)
        .await
        .unwrap();
    let err = res.into_outcome(1800).unwrap_err().to_string();
    assert!(
        err.contains("User not found."),
        "error surfaces provider message from stdout JSON: {err}"
    );

    // Custom plain-text output preserves interior blank lines and trailing unterminated line.
    let spec2 = ProcessSpec::new("/usr/bin/printf", dir.path(), Parser::Custom);
    let mut spec2 = spec2;
    spec2.args = vec!["alpha\n\nbeta".into()];
    let (tx2, _rx2) = tokio::sync::mpsc::channel(64);
    let res2 = run_process(
        &spec2,
        dir.path(),
        "sys",
        Some("in"),
        tx2,
        tokio::sync::watch::channel(false).1,
    )
    .await
    .unwrap();
    assert_eq!(res2.answer, "alpha\n\nbeta");
}
