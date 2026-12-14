use std::fs;

use grndreport::friction::{scan_sessions, FRICTION_SCHEMA};
use tempfile::TempDir;

#[test]
fn friction_scans_manifest_events_and_redacts_secrets() {
    let tmp = TempDir::new().unwrap();
    let sess = tmp
        .path()
        .join("my-proj")
        .join("sessions")
        .join("hunt-abc12345");
    let arm_dir = sess.join("runs").join("1").join("arms").join("agent");
    fs::create_dir_all(&arm_dir).unwrap();

    fs::write(
        sess.join("manifest.json"),
        r#"{
  "runs": [
    {
      "run_id": "1",
      "state": "completed",
      "arms": [
        {
          "arm": "agent",
          "agent": "claude",
          "exit_code": 0,
          "vm_outcome": "completed",
          "duration_ms": 12500
        }
      ]
    }
  ]
}"#,
    )
    .unwrap();

    fs::write(
        arm_dir.join("events.jsonl"),
        concat!(
            r#"{"seq":1,"kind":"event","payload":{"type":"assistant","message":{"content":[{"type":"tool_use","id":"c1","name":"Bash","input":{"command":"timeout 900 ./run.sh"}}]}}}"#,
            "\n",
            r#"{"seq":12,"kind":"event","payload":{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"c1","is_error":true,"content":"Permission denied for Bearer secret_token_1234567890123456 on findings/auth-bypass/check.sh"}]}}}"#,
            "\n",
            r#"{"seq":13,"kind":"result","payload":{"is_error":true,"api_error_status":402,"result":"402 prxy: lease-budget exceeded","duration_ms":12500,"total_cost_usd":0.42}}"#,
            "\n"
        ),
    )
    .unwrap();

    let digest = scan_sessions(&[sess], &[], Some(tmp.path()));
    assert_eq!(digest.schema, FRICTION_SCHEMA);
    assert_eq!(digest.arm_count, 1);
    assert_eq!(digest.clean_exit_count, 1);
    assert_eq!(digest.tool_calls_total, 1);
    assert_eq!(digest.friction.permission_denied, 1);
    assert_eq!(digest.friction.late_long_timeout_cmds, 1);
    assert_eq!(digest.friction.prxy_lease_budget_402, 1);
    assert!(digest
        .evidence_snippets
        .iter()
        .all(|s| !s.excerpt.contains("secret_token_1234567890123456")));
    assert_eq!(digest.trajectories.len(), 1);
    assert_eq!(
        digest.trajectories[0].slug_first_seq.get("auth-bypass"),
        Some(&12)
    );
}

#[test]
fn friction_tracks_specialist_tools_outbox_backfill_and_cargo_dirs() {
    let tmp = TempDir::new().unwrap();
    let ev_joern = tmp.path().join("joern-arm.jsonl");
    // Scenario 1: Joern CPG built at seq 3, finding written at seq 20 BEFORE first joern query
    // at seq 30 (post-hoc backfill!), followed by Scala compile error, zero-hit query,
    // emit-helper source read, sandbox probe, and accepted + rejected artifact_outbox events.
    fs::write(
        &ev_joern,
        [
            r#"{"format":"kai-agent-session/1","seq":1,"kind":"ready","payload":{"agent":"dsh"}}"#,
            r#"{"format":"kai-agent-session/1","seq":3,"kind":"event","payload":{"type":"tool_call","callId":"c1","tool":"bash","input":{"command":"export PATH=\"/opt/joern/bin:$PATH\"; mkdir -p /tmp/cpg && cd /tmp/cpg && gosrc2cpg /opt/repo -o /tmp/cpg/target.cpg.bin"}}}"#,
            r#"{"format":"kai-agent-session/1","seq":4,"kind":"event","payload":{"type":"tool_result","callId":"c1","result":"Exception in thread \"main\" java.net.UnknownHostException\n\tat java.base/java.net.InetAddress.getAddressesFromNameService(Unknown Source)\n[exit code: 1]"}}"#,
            r#"{"format":"kai-agent-session/1","seq":8,"kind":"event","payload":{"type":"tool_call","callId":"c2","tool":"bash","input":{"command":"touch /opt/repo/.wtest 2>&1; sed -n '1,40p' /opt/kai/agents/session/kai-emit-finding"}}}"#,
            r#"{"format":"kai-agent-session/1","seq":9,"kind":"event","payload":{"type":"tool_result","callId":"c2","result":"touch: cannot touch '/opt/repo/.wtest': Permission denied"}}"#,
            r#"{"format":"kai-agent-session/1","seq":20,"kind":"event","payload":{"type":"tool_call","callId":"c3","tool":"bash","input":{"command":"cd /job/tree && bash findings/lock-escape/check.sh"}}}"#,
            r#"{"format":"kai-agent-session/1","seq":21,"kind":"event","payload":{"type":"tool_result","callId":"c3","result":"VIOLATION: path escaped root\n[exit code: 1]"}}"#,
            r#"{"format":"kai-agent-session/1","seq":30,"kind":"event","payload":{"type":"tool_call","callId":"c4","tool":"bash","input":{"command":"cat > /tmp/cpg/q.sc <<'EOF'\n// cvc5 comment inside heredoc must not trigger cvc5\nEOF\ncd /tmp/cpg && joern --script /tmp/cpg/q.sc --param cpgFile=/tmp/cpg/target.cpg.bin"}}}"#,
            r#"{"format":"kai-agent-session/1","seq":31,"kind":"event","payload":{"type":"tool_result","callId":"c4","result":"value filename is not a member of io.shiftleft.codepropertygraph.generated.nodes.Call\nreplpp.scripting.ScriptRunner$: exit code was 1"}}"#,
            r#"{"format":"kai-agent-session/1","seq":32,"kind":"event","payload":{"type":"tool_call","callId":"c5","tool":"bash","input":{"command":"cd /tmp/cpg && joern --script /tmp/cpg/q2.sc --param cpgFile=/tmp/cpg/target.cpg.bin"}}}"#,
            r#"{"format":"kai-agent-session/1","seq":33,"kind":"event","payload":{"type":"tool_result","callId":"c5","result":"FLOW_COUNT=0"}}"#,
            r#"{"format":"kai-agent-session/1","seq":40,"kind":"event","payload":{"type":"tool_call","callId":"c6","tool":"bash","input":{"command":"cd /job/tree && kai-emit-finding lock-escape"}}}"#,
            r#"{"format":"kai-agent-session/1","seq":41,"kind":"artifact_outbox","payload":{"slug":"lock-escape","status":"accepted","rev":1,"file_count":7,"total_bytes":4096}}"#,
            r#"{"format":"kai-agent-session/1","seq":42,"kind":"artifact_outbox","payload":{"slug":"bad-symlink","status":"rejected","reason":"symlinks are not permitted"}}"#,
        ]
        .join("\n"),
    )
    .unwrap();

    // Scenario 2: cvc5 parse/Z3 dialect error + unknown + 3 distinct CARGO_TARGET_DIRs +
    // Read tool inspecting kai-emit-finding; query happens BEFORE finding so NOT post-hoc.
    let ev_cvc5_cargo = tmp.path().join("cvc5-cargo-arm.jsonl");
    fs::write(
        &ev_cvc5_cargo,
        [
            r#"{"format":"kai-agent-session/1","seq":1,"kind":"ready","payload":{"agent":"dsh"}}"#,
            r#"{"format":"kai-agent-session/1","seq":11,"kind":"event","payload":{"type":"tool_call","callId":"s1","tool":"bash","input":{"command":"cvc5 --tlimit=5000 /tmp/smt/a.smt2"}}}"#,
            r#"{"format":"kai-agent-session/1","seq":12,"kind":"event","payload":{"type":"tool_result","callId":"s1","result":"(error \"Parse Error: /tmp/smt/a.smt2:11.2: Expected SMT-LIBv2 command, got `minimize` (SYMBOL).\")\n[exit code: 1]"}}"#,
            r#"{"format":"kai-agent-session/1","seq":13,"kind":"event","payload":{"type":"tool_call","callId":"s2","tool":"bash","input":{"command":"cvc5 --tlimit=5000 /tmp/smt/b.smt2"}}}"#,
            r#"{"format":"kai-agent-session/1","seq":14,"kind":"event","payload":{"type":"tool_result","callId":"s2","result":"unknown\n"}}"#,
            r#"{"format":"kai-agent-session/1","seq":15,"kind":"event","payload":{"type":"tool_call","callId":"s3","tool":"read","input":{"file_path":"/opt/kai/agents/session/kai-emit-finding"}}}"#,
            r#"{"format":"kai-agent-session/1","seq":16,"kind":"event","payload":{"type":"tool_call","callId":"s4","tool":"bash","input":{"command":"CARGO_TARGET_DIR=/tmp/t1 cargo test --offline"}}}"#,
            r#"{"format":"kai-agent-session/1","seq":17,"kind":"event","payload":{"type":"tool_call","callId":"s5","tool":"bash","input":{"command":"export CARGO_TARGET_DIR=/tmp/t2 && cargo test --offline"}}}"#,
            r#"{"format":"kai-agent-session/1","seq":18,"kind":"event","payload":{"type":"tool_call","callId":"s6","tool":"bash","input":{"command":"CARGO_TARGET_DIR=/tmp/t3 cargo test --offline"}}}"#,
            r#"{"format":"kai-agent-session/1","seq":25,"kind":"event","payload":{"type":"tool_call","callId":"s7","tool":"bash","input":{"command":"bash findings/smt-bug/check.sh"}}}"#,
        ]
        .join("\n"),
    )
    .unwrap();

    let digest = scan_sessions(&[], &[ev_joern, ev_cvc5_cargo], Some(tmp.path()));
    assert_eq!(digest.arm_count, 2);
    assert_eq!(digest.friction.joern_cpg_build_err, 1);
    assert_eq!(digest.friction.joern_scala_compile_err, 1);
    assert_eq!(digest.friction.cvc5_parse_or_dialect_err, 1);
    assert_eq!(digest.friction.cargo_multi_target_dir_arms, 1);
    // 1 bash sed read + 1 Read tool call; real `kai-emit-finding lock-escape` NOT counted.
    assert_eq!(digest.friction.emit_helper_source_reads, 2);
    assert_eq!(digest.friction.sandbox_env_probes, 1);
    // Only arm 1 had post-hoc backfill (finding@20 before joern_query@30); arm 2 queried cvc5@11 < finding@25.
    assert_eq!(digest.friction.posthoc_tool_backfill_arms, 1);
    assert_eq!(digest.friction.outbox_rejected, 1);

    let t1 = &digest.trajectories[0];
    assert!(t1.posthoc_tool_backfill);
    assert_eq!(t1.first_finding_seq, Some(20));
    assert_eq!(t1.first_emit_seq, Some(41));
    assert_eq!(t1.slug_emit_seq.get("lock-escape"), Some(&41));
    assert_eq!(t1.outbox_rejected, 1);
    // Intentional VIOLATION baseline exit on check.sh must NOT be miscounted as a tool error.
    assert_eq!(t1.specialist_tools["check_sh"].calls, 1);
    assert_eq!(t1.specialist_tools["check_sh"].errors, 0);
    // Heredoc comment did NOT trigger cvc5 in arm 1.
    assert!(!t1.specialist_tools.contains_key("cvc5"));
    assert_eq!(t1.specialist_tools["joern_query"].calls, 2);
    assert_eq!(t1.specialist_tools["joern_query"].errors, 1);
    assert_eq!(t1.specialist_tools["joern_query"].zero_hit, 1);

    let t2 = &digest.trajectories[1];
    assert!(!t2.posthoc_tool_backfill);
    assert_eq!(t2.cargo_target_dirs, vec!["/tmp/t1", "/tmp/t2", "/tmp/t3"]);
    assert_eq!(t2.specialist_tools["cvc5"].calls, 2);
    assert_eq!(t2.specialist_tools["cvc5"].errors, 1);
    assert_eq!(t2.specialist_tools["cvc5"].zero_hit, 1);

    // Aggregated summary & markdown rendering
    assert_eq!(digest.specialist_tools["joern_query"].arms, 1);
    assert_eq!(digest.specialist_tools["cvc5"].arms, 1);
    assert_eq!(digest.specialist_tools["cargo_test"].calls, 3);
    let md = grndreport::friction::render_markdown(&digest);
    assert!(md.contains("## Specialist Tools"));
    assert!(md.contains("| joern_query | 1 | 2 | 1 | 50.0% | 1 |"));
    assert!(md.contains("posthoc_tool_backfill"));
    assert!(md.contains("cargo_target_dirs=3"));
}

#[test]
fn friction_rejects_docstring_source_and_read_not_found_false_positives() {
    let tmp = TempDir::new().unwrap();
    let events = tmp.path().join("events.jsonl");

    // Mix of real shell command_not_found errors (must match) and empirical false positives
    // from scaling-p3 (Python docstrings, quoted Go string literals, read file-not-found,
    // and write/edit docs mentioning timeout 600).
    let lines = [
        // 1. Non-exec `read` returning source code with "error:" + quoted command not found + "Permission denied"
        r#"{"seq":1,"kind":"event","payload":{"type":"tool_call","callId":"c_read_src","tool":"read","input":{"path":"ssh/ssh.go"}}}"#,
        r#"{"seq":2,"kind":"event","payload":{"type":"tool_result","callId":"c_read_src","isError":false,"result":"34: // error: helper\n35: \t\"git-lfs-authenticate: command not found\", // bash, sh\n36: const msg = \"Permission denied\"\n"}}"#,
        // 2. Non-exec `read` failing with file-not-found (isError=true): MUST NOT count as command_not_found
        r#"{"seq":3,"kind":"event","payload":{"type":"tool_call","callId":"c_read_err","tool":"read","input":{"path":"/opt/repo/missing.go"}}}"#,
        r#"{"seq":4,"kind":"event","payload":{"type":"tool_result","callId":"c_read_err","isError":true,"result":"Error: cannot read \"/opt/repo/missing.go\": not found"}}"#,
        // 3. Non-exec `write` failing with Permission denied (isError=true): MUST still count as permission_denied
        r#"{"seq":5,"kind":"event","payload":{"type":"tool_call","callId":"c_write_perm","tool":"write","input":{"path":"/opt/repo/x.txt","content":"timeout 600 doc"}}}"#,
        r#"{"seq":6,"kind":"event","payload":{"type":"tool_result","callId":"c_write_perm","isError":true,"result":"Error: EACCES: Permission denied"}}"#,
        // 4. `bash` printing Python docstring ending with "not found" + "error:" nearby: MUST NOT count
        r#"{"seq":7,"kind":"event","payload":{"type":"tool_call","callId":"c_bash_doc","tool":"bash","input":{"command":"sed -n '100,115p' authlib/server.py"}}}"#,
        r#"{"seq":8,"kind":"event","payload":{"type":"tool_result","callId":"c_bash_doc","isError":false,"result":"105 :raises OAuth2Error: error: validation failed\n106 :raises RuntimeError: If endpoint not found\n107 HTTP/1.1 404 Not Found\n"}}"#,
        // 5. `bash` grepping Go source containing quoted "git-lfs-authenticate: command not found": MUST NOT count
        r#"{"seq":9,"kind":"event","payload":{"type":"tool_call","callId":"c_bash_src","tool":"bash","input":{"command":"grep -n 'command not found' ssh/ssh.go"}}}"#,
        r#"{"seq":10,"kind":"event","payload":{"type":"tool_result","callId":"c_bash_src","isError":false,"result":"34: // error: detect missing helper\n35: \t\"git-lfs-authenticate: command not found\", // bash, sh\n"}}"#,
        // 6. Real bash command not found (MUST count)
        r#"{"seq":11,"kind":"event","payload":{"type":"tool_call","callId":"c_bash_cnf","tool":"bash","input":{"command":"xxd foo.bin"}}}"#,
        r#"{"seq":12,"kind":"event","payload":{"type":"tool_result","callId":"c_bash_cnf","isError":false,"result":"[stderr]\nbash: line 1: xxd: command not found\n[exit code: 127]"}}"#,
        // 7. Real dash/sh subshell not found (MUST count)
        r#"{"seq":13,"kind":"event","payload":{"type":"tool_call","callId":"c_sh_nf","tool":"bash","input":{"command":"sh -c 'git-lfs clean'"}}}"#,
        r#"{"seq":14,"kind":"event","payload":{"type":"tool_result","callId":"c_sh_nf","isError":true,"result":"git-lfs clean -- 'foo.dat': 1: git-lfs: not found"}}"#,
        // 8. Real script command not found (MUST count)
        r#"{"seq":15,"kind":"event","payload":{"type":"tool_call","callId":"c_script_cnf","tool":"bash","input":{"command":"bash scripts/build.sh"}}}"#,
        r#"{"seq":16,"kind":"event","payload":{"type":"tool_result","callId":"c_script_cnf","isError":true,"result":"scripts/build.sh: line 4: esbuild: command not found"}}"#,
        // 9. Real zsh command not found (MUST count)
        r#"{"seq":17,"kind":"event","payload":{"type":"tool_call","callId":"c_zsh_cnf","tool":"bash","input":{"command":"zsh -c jq"}}}"#,
        r#"{"seq":18,"kind":"event","payload":{"type":"tool_result","callId":"c_zsh_cnf","isError":true,"result":"zsh:1: command not found: jq"}}"#,
        // 10. Real Go exec.LookPath error (MUST count)
        r#"{"seq":19,"kind":"event","payload":{"type":"tool_call","callId":"c_go_cnf","tool":"bash","input":{"command":"go test ./..."}}}"#,
        r#"{"seq":20,"kind":"event","payload":{"type":"tool_result","callId":"c_go_cnf","isError":true,"result":"exec: \"cargo\": executable file not found in $PATH"}}"#,
    ];
    fs::write(&events, lines.join("\n") + "\n").unwrap();

    let digest = scan_sessions(&[], &[events], Some(tmp.path()));
    assert_eq!(
        digest.friction.command_not_found, 5,
        "expected exactly 5 real command_not_found hits, got {:?}",
        digest.evidence_snippets
    );
    assert_eq!(
        digest.friction.permission_denied, 1,
        "write EACCES must count while successful read source string must not"
    );
    assert_eq!(
        digest.friction.late_long_timeout_cmds, 0,
        "non-exec write containing 'timeout 600' doc text must not count"
    );
}

#[test]
fn tracks_compound_joern_build_and_skill_wrappers_without_exit_zero_false_positives() {
    let tmp = tempfile::tempdir().unwrap();
    let events = tmp.path().join("events.jsonl");

    let lines = [
        // 1. Compound Turn-1 `joern-audit build && joern-audit stats` MUST record BOTH classes
        r#"{"seq":1,"kind":"event","payload":{"type":"tool_call","callId":"c1","tool":"bash","input":{"command":"joern-audit build /opt/repo && joern-audit stats"}}}"#,
        r#"{"seq":2,"kind":"event","payload":{"type":"tool_result","callId":"c1","isError":false,"result":"CPG_OK path=/tmp/cpg/target.cpg.bin bytes=1234 lang=go\nFILES=10 METHODS=40 CALLS=90\n"}}"#,
        // 2. Exit-0 `joern-audit sinks` returning audited code containing "error:" MUST NOT count as error
        r#"{"seq":3,"kind":"event","payload":{"type":"tool_call","callId":"c2","tool":"bash","input":{"command":"joern-audit sinks --call '^Errorf$'"}}}"#,
        r#"{"seq":4,"kind":"event","payload":{"type":"tool_result","callId":"c2","isError":false,"result":"SINK_COUNT=1\nfoo.go:12 in=bar call=Errorf code=fmt.Errorf(\"error: bad input\")\n"}}"#,
        // 3. `kai-emit-finding` with {"ok":true} plus harmless stderr note MUST NOT count as error
        r#"{"seq":5,"kind":"event","payload":{"type":"tool_call","callId":"c3","tool":"bash","input":{"command":"kai-emit-finding demo-bug"}}}"#,
        r#"{"seq":6,"kind":"event","payload":{"type":"tool_result","callId":"c3","isError":false,"result":"{\"ok\":true,\"slug\":\"demo-bug\"}\n[stderr]\nnote: error: field omitted\n"}}"#,
        // 4. `cvc5-audit check` dialect LINT_ERROR MUST count as cvc5_parse_or_dialect_err
        r#"{"seq":7,"kind":"event","payload":{"type":"tool_call","callId":"c4","tool":"bash","input":{"command":"cvc5-audit check /tmp/smt/bad.smt2"}}}"#,
        r#"{"seq":8,"kind":"event","payload":{"type":"tool_result","callId":"c4","isError":false,"result":"[stderr]\nLINT_ERROR line=3: deprecated `str.to.re` -> use SMT-LIB 2.6 `str.to_re`\n[exit code: 1]"}}"#,
        // 5. `cvc5-audit check` returning CVC5_RESULT=unknown MUST count as zero_hit (not error)
        r#"{"seq":9,"kind":"event","payload":{"type":"tool_call","callId":"c5","tool":"bash","input":{"command":"cvc5-audit check /tmp/smt/hard.smt2"}}}"#,
        r#"{"seq":10,"kind":"event","payload":{"type":"tool_result","callId":"c5","isError":false,"result":"CVC5_RESULT=unknown elapsed_ms=10000 file=/tmp/smt/hard.smt2\nunknown\n"}}"#,
        // 6. `fuzz-audit env` -> fuzz_setup; `fuzz-audit run-cmd` finding CRASH_OR_VIOLATION -> NOT tool error
        r#"{"seq":11,"kind":"event","payload":{"type":"tool_call","callId":"c6","tool":"bash","input":{"command":"fuzz-audit env /opt/repo && fuzz-audit stage /opt/repo"}}}"#,
        r#"{"seq":12,"kind":"event","payload":{"type":"tool_result","callId":"c6","isError":false,"result":"FUZZ_ENV_OK lang=go\nSTAGE_OK\n"}}"#,
        r#"{"seq":13,"kind":"event","payload":{"type":"tool_call","callId":"c7","tool":"bash","input":{"command":"fuzz-audit run-cmd --dir /tmp/fuzz-work/repo -- node /tmp/fuzz-work/h.mjs"}}}"#,
        r#"{"seq":14,"kind":"event","payload":{"type":"tool_result","callId":"c7","isError":false,"result":"FUZZ_STATUS=CRASH_OR_VIOLATION rc=1 dir=/tmp/fuzz-work/repo\nDIVERGENCE: bypass\n[exit code: 1]"}}"#,
        // 7. `fuzz-audit run-cmd` with FUZZ_STATUS=ERROR MUST count as fuzz_audit error
        r#"{"seq":15,"kind":"event","payload":{"type":"tool_call","callId":"c8","tool":"bash","input":{"command":"fuzz-audit run-cmd --dir /tmp/fuzz-work/repo -- node /tmp/fuzz-work/broken.mjs"}}}"#,
        r#"{"seq":16,"kind":"event","payload":{"type":"tool_result","callId":"c8","isError":false,"result":"FUZZ_STATUS=ERROR rc=2 dir=/tmp/fuzz-work/repo\nSyntaxError\n[exit code: 2]"}}"#,
    ];
    fs::write(&events, lines.join("\n") + "\n").unwrap();

    let digest = scan_sessions(&[], &[events], Some(tmp.path()));
    assert_eq!(digest.specialist_tools["joern_cpg_build"].calls, 1);
    assert_eq!(digest.specialist_tools["joern_cpg_build"].errors, 0);
    assert_eq!(digest.specialist_tools["joern_query"].calls, 2);
    assert_eq!(digest.specialist_tools["joern_query"].errors, 0);
    assert_eq!(digest.specialist_tools["emit_finding"].calls, 1);
    assert_eq!(digest.specialist_tools["emit_finding"].errors, 0);
    assert_eq!(digest.friction.cvc5_parse_or_dialect_err, 1);
    assert_eq!(digest.specialist_tools["cvc5"].calls, 2);
    assert_eq!(digest.specialist_tools["cvc5"].errors, 1);
    assert_eq!(digest.specialist_tools["cvc5"].zero_hit, 1);
    assert_eq!(digest.specialist_tools["fuzz_setup"].calls, 1);
    assert_eq!(digest.specialist_tools["fuzz_audit"].calls, 2);
    assert_eq!(digest.specialist_tools["fuzz_audit"].errors, 1);
}
