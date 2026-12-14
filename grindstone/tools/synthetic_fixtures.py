#!/usr/bin/env python3
"""Write the synthetic transcript fixtures under tests/fixtures/projects/.

The fixtures are invented, not redacted: they can be committed. They cover
every derivation rule the sessionizer implements (cycles, streamed requests,
tool results, errors, retries, denials, sidechains, queueing, interrupts,
file touches, file reads by tool and by shell command) plus malformed lines
and unknown entry types, and every shape
the texts and tool inputs are read from (text blocks beside tool results,
meta entries, Codex history copies, nested tool items, voice transcripts,
a fork's inherited history). Edit the entries
here and regenerate; the snapshots under tests/snapshots/ pin the output.

Usage: synthetic_fixtures.py   (from anywhere; paths are relative to this file)
"""
import json
import pathlib
import urllib.parse

ROOT = pathlib.Path(__file__).resolve().parent.parent / "tests" / "fixtures" / "projects"
PROJECT = "-home-dev-synthetic"
CWD = "/home/dev/synthetic"
SESSION_A = "3f1c0a52-0000-4000-8000-00000000000a"
SESSION_B = "3f1c0a52-0000-4000-8000-00000000000b"
SESSION_C = "3f1c0a52-0000-4000-8000-00000000000c"
MODEL = "claude-test-model"


def ts(clock):
    return f"2026-08-10T{clock}Z"


def envelope(kind, uuid, clock, **extra):
    entry = {
        "type": kind,
        "uuid": uuid,
        "timestamp": ts(clock),
        "sessionId": SESSION_A,
        "cwd": CWD,
        "gitBranch": "main",
        # inside the range the claude-code/2.1 adapter is verified for
        "version": "2.1.300",
        "entrypoint": "cli",
        "isSidechain": False,
        "userType": "external",
    }
    entry.update(extra)
    return entry


def usage(inp, out, cache_read=0, cache_write=0, thinking=0):
    u = {
        "input_tokens": inp,
        "output_tokens": out,
        "cache_read_input_tokens": cache_read,
        "cache_creation_input_tokens": cache_write,
        "cache_creation": {
            "ephemeral_5m_input_tokens": cache_write,
            "ephemeral_1h_input_tokens": 0,
        },
        "service_tier": "standard",
    }
    if thinking:
        u["output_tokens_details"] = {"thinking_tokens": thinking}
    return u


def assistant(uuid, clock, request_id, content, stop_reason, u, message_id=None, **extra):
    """`message.id` is `msg_<requestId>` unless given; without either, none."""
    message_id = message_id or (request_id and f"msg_{request_id}")
    msg = {"id": message_id} if message_id else {}
    msg |= {
        "type": "message",
        "role": "assistant",
        "model": MODEL,
        "content": content,
        "stop_reason": stop_reason,
        "usage": u,
    }
    entry = envelope("assistant", uuid, clock, message=msg, effort="high", **extra)
    if request_id is not None:
        entry["requestId"] = request_id
    return entry


def prompt(uuid, clock, prompt_id, text, **extra):
    return envelope(
        "user", uuid, clock, promptId=prompt_id,
        message={"role": "user", "content": text}, **extra,
    )


def tool_result(uuid, clock, prompt_id, tool_use_id, content, is_error=False, beside=(), **extra):
    """`beside`: further content blocks after the tool result (user feedback)."""
    block = {"type": "tool_result", "tool_use_id": tool_use_id, "content": content}
    if is_error:
        block["is_error"] = True
    return envelope(
        "user", uuid, clock, promptId=prompt_id,
        message={"role": "user", "content": [block, *beside]}, **extra,
    )


def tool_use(tool_id, name, tool_input):
    return {"type": "tool_use", "id": tool_id, "name": name, "input": tool_input}


def text(t):
    return {"type": "text", "text": t}


def thinking(t):
    return {"type": "thinking", "thinking": t, "signature": ""}


FETCH = f"{CWD}/src/fetch.ts"
DOCS = f"{CWD}/docs/fetch.md"
RETRY = f"{CWD}/src/retry.ts"
FLOW = f"{CWD}/docs/flow.png"
FETCH_LINES = ["export async function fetchJson(url) {",
               "  return (await fetch(url)).json()",
               "}"]
# what the CLI returns instead of the content of a file it has already shown
UNCHANGED = ("Wasted call — file unchanged since your last Read. "
             "Refer to that earlier tool_result instead.")


def numbered(start, lines):
    """A Read result's text: each line after its number and a tab."""
    return "\n".join(f"{start + i}\t{line}" for i, line in enumerate(lines))


def read_record(path, start, lines, total):
    """The CLI's own record of a text Read, `toolUseResult` on the result's entry."""
    return {"type": "text", "file": {"filePath": path, "content": "\n".join(lines),
                                     "numLines": len(lines), "startLine": start,
                                     "totalLines": total}}

# outputs the CLI moved to files below <session>/tool-results/ (names invented)
PERSISTED_KEPT = "b7kept01.txt"
PERSISTED_GONE = "b7gone02.txt"
PERSISTED_KEPT_TEXT = ("running 120 tests\n" + "test fetch::retries ... ok\n" * 120
                       + "test result: ok. 120 passed; 0 failed\n")


def persisted_path(name):
    return f"/home/dev/.claude/projects/{PROJECT}/{SESSION_A}/tool-results/{name}"


def persisted_preview(name):
    return ("<persisted-output>\nOutput too large. Full output saved to: "
            f"{persisted_path(name)}\n\nPreview (first 2KB):\nrunning 120 tests\n"
            "</persisted-output>")


session_a = [
    {"type": "permission-mode", "permissionMode": "default", "sessionId": SESSION_A},
    # passthrough queue: dequeued after 50 ms, so the prompt is not "queued"
    {"type": "queue-operation", "operation": "enqueue", "timestamp": ts("10:00:00.000"),
     "sessionId": SESSION_A, "content": "Add a retry to the fetch helper"},
    {"type": "queue-operation", "operation": "dequeue", "timestamp": ts("10:00:00.050"),
     "sessionId": SESSION_A},
    # cycle 1: chat prompt
    prompt("a-u01", "10:00:00.100", "p1", "Add a retry to the fetch helper"),
    # one request streamed as two entries; the second carries the final usage
    assistant("a-a01", "10:00:02.000", "req_01",
              [{"type": "thinking", "thinking": "Read the helper first.", "signature": "sig"}],
              None, usage(12, 40, 1000, 200, thinking=30)),
    assistant("a-a02", "10:00:02.500", "req_01", [text("I'll read the helper.")],
              None, usage(12, 95, 1000, 200, thinking=30)),
    assistant("a-a03", "10:00:03.000", "req_02",
              [tool_use("toolu_01", "Read", {"file_path": FETCH})],
              "tool_use", usage(3, 20, 1200)),
    tool_result("a-u02", "10:00:03.400", "p1", "toolu_01", numbered(1, FETCH_LINES),
                toolUseResult=read_record(FETCH, 1, FETCH_LINES, 3)),
    # failed edit, then a retry on the same file
    assistant("a-a04", "10:00:05.000", "req_03",
              [tool_use("toolu_02", "Edit", {"file_path": FETCH, "old_string": "fetch(url)",
                                             "new_string": "fetchWithRetry(url)"})],
              "tool_use", usage(3, 60, 1300)),
    tool_result("a-u03", "10:00:05.200", "p1", "toolu_02",
                "<tool_use_error>String to replace not found in file.</tool_use_error>",
                is_error=True),
    assistant("a-a05", "10:00:07.000", "req_04",
              [tool_use("toolu_03", "Edit", {"file_path": FETCH, "old_string": "(await fetch(url))",
                                             "new_string": "(await fetchWithRetry(url))"})],
              "tool_use", usage(3, 70, 1400)),
    tool_result("a-u04", "10:00:07.300", "p1", "toolu_03",
                "The file has been updated successfully."),
    {"type": "file-history-delta", "trackingPath": FETCH, "timestamp": ts("10:00:07.310")},
    # denied command
    assistant("a-a06", "10:00:08.000", "req_05",
              [tool_use("toolu_04", "Bash", {"command": "  npm test  ", "description": "Run tests"})],
              "tool_use", usage(3, 30, 1500)),
    # the user rejects it with feedback: a text block beside the result
    tool_result("a-u05", "10:00:12.000", "p1", "toolu_04",
                "The user doesn't want to proceed with this tool use. The tool use was rejected.",
                is_error=True, toolDenialKind="user_rejected",
                beside=[text("Run the unit tests only.")]),
    # a command run after a `cd`: the entries carry the new cwd, and the error
    # result states the exit status; the grep after it exits 1 without error
    assistant("a-a06b", "10:00:12.300", "req_05b",
              [tool_use("toolu_08", "Bash", {"command": "npm run lint", "description": "Lint"})],
              "tool_use", usage(3, 20, 1550), cwd=f"{CWD}/src"),
    tool_result("a-u05b", "10:00:12.500", "p1", "toolu_08",
                "Exit code 2\nfetch.ts: 1 problem", is_error=True, cwd=f"{CWD}/src"),
    assistant("a-a06c", "10:00:12.600", "req_05c",
              [tool_use("toolu_09", "Bash", {"command": "grep -r TODO .", "description": "Find TODOs"})],
              "tool_use", usage(3, 20, 1560), cwd=f"{CWD}/src"),
    tool_result("a-u05c", "10:00:12.700", "p1", "toolu_09", "No matches found",
                cwd=f"{CWD}/src"),
    # outputs the CLI moved to <session>/tool-results/: the result is a
    # preview naming the file, toolUseResult names it too
    assistant("a-a06d", "10:00:12.750", "req_05d",
              [tool_use("toolu_10", "Bash", {"command": "cargo test", "description": "Test"})],
              "tool_use", usage(3, 20, 1570)),
    tool_result("a-u05d", "10:00:12.800", "p1", "toolu_10", persisted_preview(PERSISTED_KEPT),
                toolUseResult={"stdout": "", "stderr": "", "interrupted": False,
                               "isImage": False, "noOutputExpected": False,
                               "persistedOutputPath": persisted_path(PERSISTED_KEPT),
                               "persistedOutputSize": len(PERSISTED_KEPT_TEXT)}),
    assistant("a-a06e", "10:00:12.850", "req_05e",
              [tool_use("toolu_11", "Bash", {"command": "cargo test", "description": "Test"})],
              "tool_use", usage(3, 20, 1580)),
    tool_result("a-u05e", "10:00:12.900", "p1", "toolu_11", persisted_preview(PERSISTED_GONE),
                toolUseResult={"stdout": "", "stderr": "", "interrupted": False,
                               "isImage": False, "noOutputExpected": False,
                               "persistedOutputPath": persisted_path(PERSISTED_GONE),
                               "persistedOutputSize": 90000}),
    # reads. A part of a file: the CLI's record says which lines came back
    # (the file ends before the limit). The same part again: a note, no
    # content. A file that is not there: an error, no read. An image.
    assistant("a-r01", "10:00:12.905", "req_r01",
              [tool_use("toolu_r1", "Read", {"file_path": RETRY, "offset": 40, "limit": 20})],
              "tool_use", usage(3, 20, 1581)),
    tool_result("a-r01r", "10:00:12.910", "p1", "toolu_r1",
                numbered(40, [f"const step{n} = {n}" for n in range(40, 52)]),
                toolUseResult=read_record(RETRY, 40, [f"const step{n} = {n}" for n in range(40, 52)], 51)),
    assistant("a-r02", "10:00:12.915", "req_r02",
              [tool_use("toolu_r2", "Read", {"file_path": RETRY, "offset": 40, "limit": 20})],
              "tool_use", usage(3, 20, 1582)),
    tool_result("a-r02r", "10:00:12.920", "p1", "toolu_r2", UNCHANGED,
                toolUseResult={"type": "file_unchanged", "file": {"filePath": RETRY}}),
    assistant("a-r03", "10:00:12.925", "req_r03",
              [tool_use("toolu_r3", "Read", {"file_path": f"{CWD}/src/gone.ts"})],
              "tool_use", usage(3, 20, 1583)),
    tool_result("a-r03r", "10:00:12.930", "p1", "toolu_r3",
                "File does not exist. Note: your current working directory is /home/dev/synthetic.",
                is_error=True, toolUseResult="Error: File does not exist."),
    assistant("a-r04", "10:00:12.935", "req_r04",
              [tool_use("toolu_r4", "Read", {"file_path": FLOW})],
              "tool_use", usage(3, 20, 1584)),
    tool_result("a-r04r", "10:00:12.940", "p1", "toolu_r4",
                [{"type": "image", "source": {"type": "base64", "media_type": "image/png",
                                              "data": "iVBORw0KGgo="}}],
                toolUseResult={"type": "image", "file": {"base64": "iVBORw0KGgo=", "type": "image/png",
                                                         "originalSize": 8,
                                                         "dimensions": {"originalWidth": 1, "originalHeight": 1}}}),
    # reads by command, run in src/: a range, then after a `cd` a pipe that
    # narrows a whole file to its first lines
    assistant("a-r05", "10:00:12.945", "req_r05",
              [tool_use("toolu_r5", "Bash", {"command": "sed -n '10,30p' retry.ts && cd ../docs && cat fetch.md | head -n 5",
                                             "description": "Read"})],
              "tool_use", usage(3, 20, 1585), cwd=f"{CWD}/src"),
    tool_result("a-r05r", "10:00:12.950", "p1", "toolu_r5", "const step10 = 10\n# fetch",
                cwd=f"{CWD}/src"),
    # numbered lines of a range, the last lines of a file (which ones the
    # command does not say), and what is no read: lines picked by grep,
    # output sent to a file
    assistant("a-r06", "10:00:12.955", "req_r06",
              [tool_use("toolu_r6", "Bash", {"command": "nl -ba fetch.ts | sed -n '2,3p'; tail -n 3 retry.ts; "
                                                        "grep -n retry fetch.ts | head -3; cat fetch.ts > /tmp/copy.ts",
                                             "description": "Read"})],
              "tool_use", usage(3, 20, 1586), cwd=f"{CWD}/src"),
    tool_result("a-r06r", "10:00:12.960", "p1", "toolu_r6",
                "     2\t  return (await fetch(url)).json()\n     3\t}\nconst step51 = 51",
                cwd=f"{CWD}/src"),
    # a command that fails read nothing
    assistant("a-r07", "10:00:12.965", "req_r07",
              [tool_use("toolu_r7", "Bash", {"command": "cat missing.ts", "description": "Read"})],
              "tool_use", usage(3, 20, 1587), cwd=f"{CWD}/src"),
    tool_result("a-r07r", "10:00:12.970", "p1", "toolu_r7",
                "Exit code 1\ncat: missing.ts: No such file or directory", is_error=True,
                cwd=f"{CWD}/src"),
    # subagent launch; its transcript lives in <session>/subagents/
    assistant("a-a07", "10:00:13.000", "req_06",
              [tool_use("toolu_05", "Agent", {"description": "Find call sites",
                                              "prompt": "Find callers of fetchJson",
                                              "subagent_type": "Explore"})],
              "tool_use", usage(3, 50, 1600)),
    tool_result("a-u06", "10:00:21.000", "p1", "toolu_05",
                [text("Found 2 call sites.")]),
    # commits as agents run them;
    # the shas need not exist: grindstone reads no git
    # C1 direct, with the header line
    assistant("a-c01", "10:00:21.050", "req_c01",
              [tool_use("toolu_c1", "Bash", {"command": "git add src/fetch.ts && git commit -m 'fix: retry fetch'",
                                             "description": "Commit"})],
              "tool_use", usage(3, 20, 1600)),
    tool_result("a-c01r", "10:00:21.150", "p1", "toolu_c1",
                "[main 1a2b3c4] fix: retry fetch\n 1 file changed, 2 insertions(+), 1 deletion(-)"),
    # C2 a heredoc message in a substitution, quiet, then a probe of HEAD
    assistant("a-c02", "10:00:21.200", "req_c02",
              [tool_use("toolu_c2", "Bash", {"command": "git commit -q -m \"$(cat <<'EOF'\nfeat(fetch): backoff (jitter)\n\n"
                                                        "Co-Authored-By: Synthetic <noreply@example.invalid>\nEOF\n)\" "
                                                        "&& git log --oneline -1", "description": "Commit"})],
              "tool_use", usage(3, 20, 1610)),
    tool_result("a-c02r", "10:00:21.300", "p1", "toolu_c2", "5d6e7f8 feat(fetch): backoff (jitter)"),
    # C3 a commit, then a failing test in the same command: an error, exit 101,
    # and the commit happened
    assistant("a-c03", "10:00:21.350", "req_c03",
              [tool_use("toolu_c3", "Bash", {"command": "git commit -qam 'wip: tests' && cargo test 2>&1 | tail -3",
                                             "description": "Commit and test"})],
              "tool_use", usage(3, 20, 1620)),
    tool_result("a-c03r", "10:00:21.600", "p1", "toolu_c3",
                "Exit code 101\ntest result: FAILED. 3 passed; 1 failed", is_error=True),
    # C4 git -C into a sibling checkout
    assistant("a-c04", "10:00:21.650", "req_c04",
              [tool_use("toolu_c4", "Bash", {"command": "git -C ../docs-site commit -m 'docs: fetch retries'",
                                             "description": "Commit docs"})],
              "tool_use", usage(3, 20, 1630)),
    tool_result("a-c04r", "10:00:21.700", "p1", "toolu_c4", "[main 9a8b7c6] docs: fetch retries"),
    # C5 nothing to commit: it fails, no commit
    assistant("a-c05", "10:00:21.750", "req_c05",
              [tool_use("toolu_c5", "Bash", {"command": "git commit -m 'nothing'", "description": "Commit"})],
              "tool_use", usage(3, 20, 1640)),
    tool_result("a-c05r", "10:00:21.800", "p1", "toolu_c5",
                "Exit code 1\nOn branch main\nnothing to commit, working tree clean", is_error=True),
    # C6 the message on stdin from a here-document, a root commit
    assistant("a-c06", "10:00:21.850", "req_c06",
              [tool_use("toolu_c6", "Bash", {"command": "git commit -F - <<'MSG'\nchore: stdin message\n\nbody\nMSG",
                                             "description": "Commit"})],
              "tool_use", usage(3, 20, 1650)),
    tool_result("a-c06r", "10:00:21.950", "p1", "toolu_c6",
                "[main (root-commit) 0f1e2d3] chore: stdin message"),
    # a background agent: spawned in cycle 1, its first entry lands in cycle 2
    assistant("a-a07b", "10:00:22.000", "req_06b",
              [tool_use("toolu_07", "Agent", {"description": "Watch the build",
                                              "prompt": "Watch the build", "run_in_background": True,
                                              "subagent_type": "general-purpose"})],
              "tool_use", usage(3, 20, 1650)),
    tool_result("a-u06b", "10:00:22.100", "p1", "toolu_07", "Async agent launched."),
    assistant("a-a08", "10:00:23.000", "req_07", [text("Added a retry around fetchJson.")],
              "end_turn", usage(3, 25, 1700)),
    envelope("system", "a-s01", "10:00:23.500", subtype="turn_duration", durationMs=23400),
    # Claude Code's running totals; a later one supersedes this
    {"type": "cost-state", "sessionId": SESSION_A, "startTime": 1786356000000,
     "totalCostUSD": 0.5, "hasUnknownModelCost": False, "totalAPIDuration": 15000,
     "totalAPIDurationWithoutRetries": 14000, "totalToolDuration": 9000, "totalDuration": 23400,
     "totalLinesAdded": 3, "totalLinesRemoved": 1, "modelUsage": {}},
    # malformed line (written raw below) and an entry type grindstone knows and skips
    "MALFORMED",
    {"type": "ai-title", "aiTitle": "Retry fetch helper", "sessionId": SESSION_A},
    # cycle 2: slash command after a short pause
    prompt("a-u07", "10:05:00.000", "p2",
           "<command-name>/review</command-name>\n<command-args></command-args>"),
    assistant("a-a09", "10:05:03.000", "req_08", [text("Looks good.")], "end_turn",
              usage(2, 10, 1800)),
    # cycle 3: queued behind agent work for 6 s
    {"type": "queue-operation", "operation": "enqueue", "timestamp": ts("10:05:04.000"),
     "sessionId": SESSION_A, "content": "also update the docs"},
    {"type": "queue-operation", "operation": "dequeue", "timestamp": ts("10:05:10.000"),
     "sessionId": SESSION_A},
    # a prompt of several blocks: every non-empty text block is a text of its own
    envelope("user", "a-u08", "10:05:10.010", promptId="p3", message={"role": "user", "content": [
        text("also update the docs"),
        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="}},
        text(""),
        text("keep it short")]}),
    assistant("a-a10", "10:05:12.000", "req_09",
              [tool_use("toolu_06", "Write", {"file_path": DOCS, "content": "# fetch"})],
              "tool_use", usage(2, 40, 1900)),
    # interrupt: toolu_06 never gets a result
    envelope("user", "a-u09", "10:05:13.000", promptId="p3",
             message={"role": "user", "content": [text("[Request interrupted by user for tool use]")]}),
    {"type": "file-history-snapshot", "messageId": "a-u09", "isSnapshotUpdate": False,
     "snapshot": {"messageId": "a-u09", "timestamp": ts("10:05:14.000"),
                  "trackedFileBackups": {
                      FETCH: {"backupFileName": "fetch@v1", "version": 1},
                      DOCS: {"backupFileName": None, "version": 1}}}},
    envelope("user", "a-u10", "10:05:15.000", isMeta=True,
             message={"role": "user", "content": "<local-command-caveat>Caveat</local-command-caveat>"}),
    # same promptId again: continuation of cycle 3, not a new prompt
    prompt("a-u11", "10:05:20.000", "p3", "continue"),
    # a response without requestId, streamed as two entries (one per content
    # block): they share message.id, which keys the request
    assistant("a-a11", "10:05:21.000", None, [thinking("Check the docs path.")], "end_turn",
              usage(2, 15, 2000), message_id="msg_a11", version="2.1.301"),
    assistant("a-a11b", "10:05:22.000", None, [text("Docs updated.")], "end_turn",
              usage(2, 15, 2000), message_id="msg_a11", version="2.1.301"),
    # neither requestId nor message.id (not seen in real transcripts): keyed by
    # the entry uuid, reported as missing_field
    assistant("a-a12", "10:05:23.000", None, [text("Nothing else to change.")], "end_turn",
              usage(1, 6, 2050), version="2.1.301"),
    {"type": "cost-state", "sessionId": SESSION_A, "startTime": 1786356000000,
     "totalCostUSD": 1.25, "hasUnknownModelCost": False, "totalAPIDuration": 31000,
     "totalAPIDurationWithoutRetries": 29500, "totalToolDuration": 12000, "totalDuration": 322000,
     "totalLinesAdded": 7, "totalLinesRemoved": 2, "modelUsage": {}},
    # a resumed session: the next Claude Code process counts from zero again
    {"type": "cost-state", "sessionId": SESSION_A, "startTime": 1786356900000,
     "totalCostUSD": 0.25, "hasUnknownModelCost": True, "totalAPIDuration": 4000,
     "totalAPIDurationWithoutRetries": 4000, "totalToolDuration": 0, "totalDuration": 5000,
     "totalLinesAdded": 0, "totalLinesRemoved": 0, "modelUsage": {}},
]

subagent_a1 = [
    envelope("user", "s-u01", "10:00:13.500", isSidechain=True, agentId="a1",
             message={"role": "user", "content": "Find callers of fetchJson"}),
    assistant("s-a01", "10:00:15.000", "req_s1",
              [tool_use("toolu_s1", "Grep", {"pattern": "fetchJson", "path": f"{CWD}/src"})],
              "tool_use", usage(5, 30, 500), isSidechain=True, agentId="a1"),
    tool_result("s-u02", "10:00:15.200", None, "toolu_s1", "src/a.ts\nsrc/b.ts",
                beside=[text("Skip the tests directory.")], isSidechain=True, agentId="a1"),
    # a subagent's entries carry no toolUseResult: the lines a Read returned
    # are known from the numbers its text carries
    assistant("s-a01b", "10:00:16.000", "req_s1b",
              [tool_use("toolu_s2", "Read", {"file_path": f"{CWD}/src/a.ts", "offset": 3, "limit": 2})],
              "tool_use", usage(5, 20, 550), isSidechain=True, agentId="a1"),
    tool_result("s-u02b", "10:00:16.200", None, "toolu_s2",
                numbered(3, ["import { fetchJson } from './fetch'", "fetchJson(url)"]),
                isSidechain=True, agentId="a1"),
    assistant("s-a01c", "10:00:17.000", "req_s1c",
              [tool_use("toolu_s2c", "Bash", {"command": "cat src/b.ts", "description": "Read"})],
              "tool_use", usage(5, 20, 560), isSidechain=True, agentId="a1"),
    tool_result("s-u02c", "10:00:17.200", None, "toolu_s2c", "fetchJson(other)",
                isSidechain=True, agentId="a1"),
    assistant("s-a02", "10:00:20.000", "req_s2", [text("Found 2 call sites.")],
              "end_turn", usage(5, 12, 600), isSidechain=True, agentId="a1"),
]

def sub_entry(kind_fn, *args, agent, **extra):
    return kind_fn(*args, isSidechain=True, agentId=agent, **extra)


# background agent a2: first entry after prompt p2, spawns a nested agent
subagent_a2 = [
    sub_entry(envelope, "user", "s2-u01", "10:05:01.000", agent="a2",
              message={"role": "user", "content": "Watch the build"}),
    sub_entry(assistant, "s2-a01", "10:05:02.000", "req_s21",
              [tool_use("toolu_s3", "Agent", {"description": "Check logs", "prompt": "Check logs",
                                              "subagent_type": "Explore"})],
              "tool_use", usage(4, 18, 300), agent="a2"),
    sub_entry(tool_result, "s2-u02", "10:05:06.000", None, "toolu_s3", "Logs are clean.",
              agent="a2"),
    sub_entry(assistant, "s2-a02", "10:05:07.000", "req_s22", [text("Build is green.")],
              "end_turn", usage(4, 9, 320), agent="a2"),
]

# nested agent spawned by a2; its file sorts before a2's
subagent_0n1 = [
    sub_entry(envelope, "user", "n1-u01", "10:05:02.500", agent="0n1",
              message={"role": "user", "content": "Check logs"}),
    sub_entry(assistant, "n1-a01", "10:05:05.000", "req_n11", [text("Logs are clean.")],
              "end_turn", usage(2, 6, 100), agent="0n1"),
]

# names a spawning tool call no transcript holds
subagent_u1 = [
    sub_entry(envelope, "user", "u1-u01", "10:05:11.000", agent="u1",
              message={"role": "user", "content": "Orphaned task"}),
    sub_entry(assistant, "u1-a01", "10:05:11.500", "req_u11", [text("Done.")], "end_turn",
              usage(1, 2), agent="u1"),
]

# workflow agent: no spawning tool call, lives under workflows/<run>/
subagent_w1 = [
    sub_entry(envelope, "user", "w1-u01", "10:00:30.000", agent="w1",
              message={"role": "user", "content": "Review the diff"}),
    sub_entry(assistant, "w1-a01", "10:00:33.000", "req_w11", [text("No findings.")],
              "end_turn", usage(6, 14, 700), agent="w1"),
]

META = {
    "agent-a1": {"agentType": "Explore", "isBuiltIn": True, "description": "Find call sites",
                 "toolUseId": "toolu_05", "spawnDepth": 1, "finished": True},
    "agent-a2": {"agentType": "general-purpose", "isBuiltIn": True,
                 "description": "Watch the build", "toolUseId": "toolu_07", "spawnDepth": 1,
                 "finished": False},
    "agent-0n1": {"agentType": "Explore", "isBuiltIn": True, "description": "Check logs",
                  "toolUseId": "toolu_s3", "parentAgentId": "a2", "spawnDepth": 2,
                  "finished": True},
    "agent-u1": {"agentType": "Explore", "description": "Orphaned task",
                 "toolUseId": "toolu_missing", "spawnDepth": 1},
    "agent-w1": {"agentType": "general-purpose", "description": "Review the diff",
                 "spawnDepth": 1, "workflowPhase": "review", "finished": True},
}

session_b = [
    {**prompt("b-u01", "10:02:00.000", "pb1", "What does fetchJson return?"),
     "sessionId": SESSION_B, "cwd": f"{CWD}/other", "entrypoint": "sdk-ts", "gitBranch": None},
    {**assistant("b-a01", "10:02:04.000", "req_b1", [text("Parsed JSON.")], "end_turn",
                 usage(4, 8)),
     "sessionId": SESSION_B, "cwd": f"{CWD}/other", "entrypoint": "sdk-ts", "gitBranch": None},
    {"timestamp": ts("10:03:00.000"), "sessionId": SESSION_B, "note": "entry without a type"},
]

session_c = [
    {"type": "summary", "summary": "An imported title only", "leafUuid": "c-u01"},
]


def write(path, entries):
    path.parent.mkdir(parents=True, exist_ok=True)
    lines = []
    for e in entries:
        if e == "MALFORMED":
            lines.append('{"type":"assistant","uuid":"a-broken",')
        else:
            lines.append(json.dumps(e, separators=(",", ":")))
    path.write_text("\n".join(lines) + "\n")


project = ROOT / PROJECT
subagents = project / SESSION_A / "subagents"
write(project / f"{SESSION_A}.jsonl", session_a)
write(subagents / "agent-a1.jsonl", subagent_a1)
write(subagents / "agent-a2.jsonl", subagent_a2)
write(subagents / "agent-0n1.jsonl", subagent_0n1)
write(subagents / "agent-u1.jsonl", subagent_u1)
write(subagents / "workflows" / "wf_test-0001" / "agent-w1.jsonl", subagent_w1)
for stem, meta in META.items():
    where = subagents / "workflows" / "wf_test-0001" if stem == "agent-w1" else subagents
    (where / f"{stem}.meta.json").write_text(json.dumps(meta, separators=(",", ":")))
# a meta file that is not JSON: reported, the transcript still counts
write(subagents / "agent-m1.jsonl", [
    sub_entry(envelope, "user", "m1-u01", "10:05:12.500", agent="m1",
              message={"role": "user", "content": "Broken meta"}),
])
(subagents / "agent-m1.meta.json").write_text('{"agentType": ')
# the moved output that is still there; the other one's file is gone
results = project / SESSION_A / "tool-results"
results.mkdir(parents=True, exist_ok=True)
(results / PERSISTED_KEPT).write_text(PERSISTED_KEPT_TEXT)
write(project / f"{SESSION_B}.jsonl", session_b)
write(project / f"{SESSION_C}.jsonl", session_c)


# ---------------------------------------------------------------------------
# Codex rollouts under tests/fixtures/codex/ (a ~/.codex root)
# ---------------------------------------------------------------------------

CODEX = ROOT.parent / "codex"
R = "0199a6f0-0000-7000-8000-0000000000a1"  # root thread
F = "0199a6f0-0000-7000-8000-0000000000f1"  # forked subagent
G = "0199a6f0-0000-7000-8000-0000000000c1"  # guardian review
A = "0199a6f0-0000-7000-8000-0000000000e1"  # archived, older format


class Rollout:
    def __init__(self):
        self.lines = []

    def add(self, kind, clock, payload, day="2026-08-10"):
        self.lines.append({"timestamp": f"{day}T{clock}Z", "type": kind,
                           "ordinal": len(self.lines), "payload": payload})
        return self

    def raw(self, text):
        self.lines.append(text)
        return self

    def text(self):
        out = []
        for l in self.lines:
            out.append(l if isinstance(l, str) else json.dumps(l, separators=(",", ":")))
        return "\n".join(out) + "\n"


def meta(thread, **extra):
    m = {"id": thread, "session_id": R, "timestamp": "2026-08-10T11:00:00.000Z",
         "cwd": "/home/dev/synthetic", "originator": "Codex Desktop",
         # inside the range the codex/0.158 adapter is verified for
         "cli_version": "0.163.0-alpha.10.2",
         "source": "vscode", "thread_source": "user", "model_provider": "openai"}
    m.update(extra)
    return m


def usage_rec(resp, thread, turn, inp, cached, out, reasoning=0):
    u = {"input_tokens": inp, "cached_input_tokens": cached, "cache_write_input_tokens": 0,
         "output_tokens": out, "reasoning_output_tokens": reasoning, "total_tokens": inp + out}
    return {"response_id": resp, "thread_id": thread, "session_id": R, "turn_id": turn,
            "root_turn_id": turn, "usage": u, "turn_token_usage": u, "thread_token_usage": u}


def item(thread, turn, it):
    return {"type": "item_completed", "thread_id": thread, "turn_id": turn,
            "started_at_ms": 0, "completed_at_ms": 0, "item": it}


def message(role, *parts, mid=None):
    """A `response_item/message`: the model's history, one part type per role."""
    kind = {"assistant": "output_text"}.get(role, "input_text")
    m = {"type": "message", "role": role, "content": [{"type": kind, "text": t} for t in parts]}
    if mid:
        m["id"] = mid
    return m


def file_uri(path):
    """A working directory as command items write it: a percent-encoded file:// URI."""
    return "file://" + urllib.parse.quote(path)


def command(cid, script, output, exit_code=0, status="completed", secs=1, cwd="/home/dev/synthetic"):
    """A command item: argv, working directory, output and how it ended."""
    return {"type": "CommandExecution", "id": cid, "process_id": "41", "source": "unified_exec_startup",
            "command": ["/usr/bin/zsh", "-lc", script], "cwd": file_uri(cwd),
            "parsed_cmd": [{"type": "unknown", "cmd": script}], "status": status,
            "aggregated_output": output, "exit_code": exit_code,
            "duration": {"secs": secs, "nanos": 250000000}}


def call(cid, name, args, namespace=None, n=0):
    c = {"type": "function_call", "id": f"fc_{cid}", "call_id": cid, "name": name,
         "arguments": json.dumps(args, separators=(",", ":"))}
    if namespace:
        c["namespace"] = namespace
    return c


def output(cid, out):
    return {"type": "function_call_output", "id": f"fco_{cid}", "call_id": cid, "output": out}


root = (Rollout()
    .add("session_meta", "11:00:00.000", meta(R, git={"branch": "main", "commit_hash": "abc123",
                                                       "repository_url": "https://example.invalid/r.git"}))
    # turn 1: a composer prompt with a failing command, its retry, a patch and an MCP error
    .add("event_msg", "11:00:01.000", {"type": "task_started", "turn_id": "t1", "started_at": 0,
                                        "turn_attribution": {"turn_id": "t1", "turn_trigger": "composer"}})
    .add("turn_context", "11:00:01.010", {"turn_id": "t1", "model": "gpt-test", "effort": "high",
                                          "cwd": "/home/dev/synthetic"})
    # the model's history: instructions, app context (an empty part kept
    # in the join), then the prompt, which the item below repeats
    .add("response_item", "11:00:01.011", message("developer", "<permissions instructions>Ask first.</permissions instructions>"))
    .add("response_item", "11:00:01.012", message("user", "<environment_context>zsh</environment_context>", "", "<cwd>/home/dev/synthetic</cwd>"))
    .add("response_item", "11:00:01.013", message("user", "Fix the flaky test"))
    .add("event_msg", "11:00:01.020", item(R, "t1", {"type": "UserMessage", "id": "u1",
                                                      "content": [{"type": "text", "text": "Fix the flaky test",
                                                                   "text_elements": []}]}))
    # voice: read for its texts only, inside the turn
    .add("realtime_item", "11:00:01.030", {"type": "realtime_session_started", "id": "rt_0", "realtime_session_id": "rs_1"})
    .add("realtime_item", "11:00:01.040", {"type": "transcript_segment", "id": "rt_1", "realtime_session_id": "rs_1",
                                            "role": "user", "text": "and keep the retry"})
    .add("response_item", "11:00:02.000", {"type": "reasoning", "id": "rs_1", "content": None,
                                            "summary": [{"type": "summary_text", "text": "Run the tests first."}]})
    .add("response_item", "11:00:02.100", call("call_1", "exec_command", {"cmd": "cargo test", "workdir": "/home/dev/synthetic"}))
    .add("token_usage_record", "11:00:02.200", usage_rec("resp_1", R, "t1", 1000, 800, 120, 80))
    .add("event_msg", "11:00:05.000", item(R, "t1", command("call_1", "cargo test", "test flaky ... FAILED",
                                                            exit_code=101, status="failed", secs=2)))
    .add("response_item", "11:00:05.010", output("call_1", "Process exited with code 101"))
    .add("event_msg", "11:00:05.020", {"type": "token_count", "info": None, "rate_limits": None})
    .add("response_item", "11:00:06.000", call("call_2", "exec_command", {"cmd": "cargo test"}))
    .add("token_usage_record", "11:00:06.100", usage_rec("resp_2", R, "t1", 1200, 1000, 60, 20))
    .add("event_msg", "11:00:09.000", item(R, "t1", command("call_2", "cargo test", "test result: ok")))
    .add("response_item", "11:00:09.010", output("call_2", "test result: ok"))
    .add("response_item", "11:00:10.000", {"type": "custom_tool_call", "id": "ctc_3", "call_id": "call_3",
                                            "name": "apply_patch", "status": "completed",
                                            "input": "*** Begin Patch\n*** Update File: src/lib.rs\n*** End Patch\n"})
    .add("token_usage_record", "11:00:10.100", usage_rec("resp_3", R, "t1", 1300, 1200, 200))
    .add("event_msg", "11:00:10.500", item(R, "t1", {"type": "FileChange", "id": "call_3", "status": "completed",
                                                      "changes": {"/home/dev/synthetic/src/lib.rs": {"type": "update", "unified_diff": "@@", "move_path": None},
                                                                  "/home/dev/synthetic/src/new.rs": {"type": "add", "content": "fn x() {}"}}}))
    .add("response_item", "11:00:10.600", {"type": "custom_tool_call_output", "id": "ctco_3", "call_id": "call_3",
                                            "output": [{"type": "input_text", "text": "Success."}]})
    .add("response_item", "11:00:11.000", call("call_4", "read_doc", {"name": "guide"}, namespace="mcp__docs__"))
    .add("token_usage_record", "11:00:11.100", usage_rec("resp_4", R, "t1", 1400, 1300, 30))
    .add("event_msg", "11:00:12.000", item(R, "t1", {"type": "McpToolCall", "id": "call_4", "server": "docs",
                                                      "tool": "read_doc", "arguments": {"name": "guide"},
                                                      "status": "completed", "result": {"isError": True},
                                                      "duration": {"secs": 0, "nanos": 40000000}}))
    .add("response_item", "11:00:12.010", output("call_4", "not found"))
    # C7 exec_command with a workdir: its command item names where it ran,
    # as a URI (read as the same path)
    .add("response_item", "11:00:12.100", call("call_c7", "exec_command",
                                               {"cmd": "git commit -m 'fix: codex commit'",
                                                "workdir": "/home/dev/synthetic/sub"}))
    .add("event_msg", "11:00:12.400", item(R, "t1", command("call_c7", "git commit -m 'fix: codex commit'",
                                                            "[main abc1234] fix: codex commit\n", secs=0,
                                                            cwd="/home/dev/synthetic/sub")))
    .add("response_item", "11:00:12.410", output("call_c7", "Chunk ID: c7\nWall time: 0.3 seconds\n"
                                                            "Process exited with code 0\nOutput:\n"
                                                            "[main abc1234] fix: codex commit\n"))
    # a read by command: the call names it, its item where it ran (the
    # workdir) and that it ended well
    .add("response_item", "11:00:12.420", call("call_r1", "exec_command",
                                               {"cmd": "sed -n '1,80p' lib.rs; cat ../docs/fetch.md",
                                                "workdir": "/home/dev/synthetic/src"}))
    .add("event_msg", "11:00:12.440", item(R, "t1", command("call_r1", "sed -n '1,80p' lib.rs; cat ../docs/fetch.md",
                                                            "fn x() {}\n# fetch\n", secs=0,
                                                            cwd="/home/dev/synthetic/src")))
    .add("response_item", "11:00:12.450", output("call_r1", "Chunk ID: r1\nWall time: 0.1 seconds\n"
                                                            "Process exited with code 0\nOutput:\n"
                                                            "fn x() {}\n# fetch\n"))
    # C8 code mode: one exec script, the commit a nested command item
    .add("response_item", "11:00:12.500", {"type": "custom_tool_call", "id": "ctc_c8", "call_id": "call_c8",
                                            "name": "exec", "status": "completed",
                                            "input": "text(await tools.exec_command({cmd: \"git commit -m 'feat: nested commit'\"}))"})
    .add("event_msg", "11:00:12.600", item(R, "t1", command("exec-0199a6f0-0000-7000-8000-0000000000c8",
                                                            "git commit -m 'feat: nested commit'",
                                                            "[main 2b3c4d5] feat: nested commit\n", secs=0)))
    .add("response_item", "11:00:12.700", {"type": "custom_tool_call_output", "id": "ctco_c8", "call_id": "call_c8",
                                            "output": [{"type": "input_text", "text": "Script completed\n"}]})
    .add("response_item", "11:00:13.000", {"type": "message", "id": "msg_1", "role": "assistant", "phase": "final_answer",
                                            "content": [{"type": "output_text", "text": "Fixed the race."}]})
    .add("token_usage_record", "11:00:13.100", usage_rec("resp_5", R, "t1", 1500, 1400, 40))
    .add("event_msg", "11:00:13.200", item(R, "t1", {"type": "AgentMessage", "id": "am_1", "phase": "final_answer",
                                                      "content": [{"type": "Text", "text": "Fixed the race."}]}))
    .add("event_msg", "11:00:13.300", {"type": "task_complete", "turn_id": "t1", "started_at": 0, "completed_at": 0,
                                        "duration_ms": 12300, "time_to_first_token_ms": 900,
                                        "last_agent_message": "Fixed the race."})
    # a compaction carries a copy of an earlier usage record: never counted
    .add("compacted", "11:00:14.000", {"message": "", "replacement_history": [],
                                        "latest_token_usage_record": usage_rec("resp_5", R, "t1", 1500, 1400, 40)})
    .add("world_state", "11:00:14.100", {"full": True, "state": {}})
    .raw('{"timestamp":"2026-08-10T11:00:14.200Z","type":"response_item","ordinal":')
    .add("mystery_record", "11:00:14.300", {"type": "future"})
    # turn 2: a heartbeat turn that spawns an agent, then is interrupted mid-command
    .add("event_msg", "11:10:00.000", {"type": "task_started", "turn_id": "t2", "started_at": 0,
                                        "turn_attribution": {"turn_id": "t2", "turn_trigger": "automation_heartbeat_scheduled"}})
    .add("turn_context", "11:10:00.010", {"turn_id": "t2", "model": "gpt-test-mini", "effort": "low"})
    .add("response_item", "11:10:01.000", call("call_5", "spawn_agent", {"task_name": "lint", "message": "Run the linter"},
                                               namespace="collaboration"))
    .add("token_usage_record", "11:10:01.100", usage_rec("resp_6", R, "t2", 500, 0, 25))
    .add("response_item", "11:10:01.500", output("call_5", "spawned"))
    # the spawned agent reports back; read for its texts only
    .add("response_item", "11:10:01.600", {"type": "agent_message", "id": "agm_1", "author": "/root/lint",
                                            "recipient": "/root", "internal_chat_message_metadata_passthrough": None,
                                            "content": [{"type": "input_text", "text": "Linter is clean."},
                                                        {"type": "encrypted_content", "encrypted_content": "opaque"}]})
    .add("response_item", "11:10:02.000", call("call_6", "exec_command", {"cmd": "sleep 100"}))
    .add("token_usage_record", "11:10:02.100", usage_rec("resp_7", R, "t2", 600, 500, 15))
    .add("event_msg", "11:10:05.000", {"type": "turn_aborted", "turn_id": "t2", "reason": "interrupted",
                                        "duration_ms": 5000})
    .add("response_item", "11:10:05.100", output("call_99", "late output of an unknown call"))
    # turn 3: a trigger grindstone does not know yet
    .add("event_msg", "11:20:00.000", {"type": "task_started", "turn_id": "t3", "started_at": 0,
                                        "turn_attribution": {"turn_id": "t3", "turn_trigger": "future_trigger"}})
    .add("event_msg", "11:20:00.100", item(R, "t3", {"type": "UserMessage", "id": "u3",
                                                      "content": [{"type": "text", "text": "And the docs?"}]}))
    # a code-mode script: one call; the tools it runs are items without a
    # call of their own, ids `exec-<uuid>`
    .add("response_item", "11:20:00.500", {"type": "custom_tool_call", "id": "ctc_7", "call_id": "call_7",
                                            "name": "exec", "status": "completed",
                                            "input": "const r = await tools.exec_command({cmd: 'ls docs'});\ntext(r.output);"})
    # its cwd a URI with escapes, read as the path
    .add("event_msg", "11:20:00.800", item(R, "t3", command("exec-00000000-0000-4000-8000-000000000001",
                                                            "ls docs", "fetch.md\n",
                                                            cwd="/home/dev/synthetic/süb dir")))
    .add("event_msg", "11:20:00.900", item(R, "t3", {"type": "McpToolCall", "id": "exec-00000000-0000-4000-8000-000000000002",
                                                      "server": "docs", "tool": "search", "arguments": {"query": "retry"},
                                                      "status": "completed", "result": {"content": []},
                                                      "duration": {"secs": 0, "nanos": 5000000}}))
    .add("event_msg", "11:20:01.000", item(R, "t3", {"type": "FileChange", "id": "exec-00000000-0000-4000-8000-000000000003",
                                                      "status": "completed", "stdout": "", "stderr": "",
                                                      "changes": {"/home/dev/synthetic/docs/fetch.md": {"type": "update", "unified_diff": "@@ -1 +1 @@", "move_path": None}}}))
    # reads inside the script: numbered lines of a range, and a command
    # that fails, which read nothing
    .add("event_msg", "11:20:01.010", item(R, "t3", command("exec-00000000-0000-4000-8000-000000000004",
                                                            "nl -ba src/lib.rs | sed -n '10,30p'",
                                                            "    10\tfn x() {}\n", secs=0)))
    .add("event_msg", "11:20:01.020", item(R, "t3", command("exec-00000000-0000-4000-8000-000000000005",
                                                            "cat docs/missing.md",
                                                            "cat: docs/missing.md: No such file or directory\n",
                                                            exit_code=1, status="failed", secs=0)))
    .add("response_item", "11:20:01.100", {"type": "custom_tool_call_output", "id": "ctco_7", "call_id": "call_7",
                                            "output": [{"type": "input_text", "text": "fetch.md"}]})
    .add("token_usage_record", "11:20:01.200", usage_rec("resp_8", R, "t3", 700, 600, 30))
    .add("event_msg", "11:20:02.000", {"type": "task_complete", "turn_id": "t3", "duration_ms": 2000,
                                        "time_to_first_token_ms": 1200})
    # voice after the last turn: texts only, outside the session's time span
    .add("realtime_item", "11:30:00.000", {"type": "transcript_segment", "id": "rt_2", "realtime_session_id": "rs_1",
                                            "role": "assistant", "text": "Docs are up to date."})
    .add("realtime_item", "11:30:00.100", {"type": "realtime_session_closed", "id": "rt_3", "realtime_session_id": "rs_1",
                                            "outcome": "closed"}))

spawn = {"subagent": {"thread_spawn": {"parent_thread_id": R, "depth": 1, "agent_path": "lint",
                                       "agent_nickname": "Lint", "agent_role": None}}}
fork = (Rollout()
    .add("session_meta", "11:10:01.200", meta(F, forked_from_id=R, parent_thread_id=R, source=spawn,
                                              thread_source="subagent", subagent_history_start_ordinal=8))
    # the parent's history, copied: no metrics, its texts and tool inputs inherited
    .add("session_meta", "11:10:01.200", meta(R))
    .add("event_msg", "11:10:01.200", {"type": "task_started", "turn_id": "t1"})
    .add("turn_context", "11:10:01.200", {"turn_id": "t1", "model": "gpt-test"})
    .add("response_item", "11:10:01.200", message("user", "Fix the flaky test"))
    .add("response_item", "11:10:01.200", call("call_1", "exec_command", {"cmd": "cargo test"}))
    .add("response_item", "11:10:01.200", output("call_1", "Process exited with code 101"))
    .add("response_item", "11:10:01.200", message("assistant", "Fixed the race.", mid="msg_1"))
    # the fork's own turn
    .add("event_msg", "11:10:01.300", {"type": "task_started", "turn_id": "f1"})
    .add("turn_context", "11:10:01.310", {"turn_id": "f1", "model": "gpt-test-mini", "effort": "low"})
    .add("token_usage_record", "11:10:02.000", usage_rec("resp_f1", F, "f1", 300, 100, 50, 10))
    .add("response_item", "11:10:02.100", {"type": "message", "id": "msg_f1", "role": "assistant",
                                            "content": [{"type": "output_text", "text": "Lint is clean."}]})
    .add("event_msg", "11:10:04.300", {"type": "task_complete", "turn_id": "f1", "duration_ms": 3000}))

guardian = (Rollout()
    .add("session_meta", "11:00:10.200", meta(G, parent_thread_id=R, source={"subagent": {"other": "guardian"}},
                                              thread_source="guardian_review", subagent_history_start_ordinal=4))
    # before the start ordinal, but not a fork: these records are its own
    .add("event_msg", "11:00:10.210", {"type": "task_started", "turn_id": "g1"})
    .add("turn_context", "11:00:10.220", {"turn_id": "g1", "model": "codex-auto-review"})
    .add("event_msg", "11:00:10.230", item(G, "g1", {"type": "UserMessage", "id": "gu1",
                                                      "content": [{"type": "text", "text": "Review this patch."}]}))
    .add("token_usage_record", "11:00:10.400", usage_rec("resp_g1", G, "g1", 2000, 0, 10))
    .add("event_msg", "11:00:10.450", {"type": "task_complete", "turn_id": "g1", "duration_ms": 240}))

archived = (Rollout()
    .add("session_meta", "09:00:00.000", meta(A, session_id=A), day="2026-08-09")
    # an older rollout: prompts as event_msg/user_message, no task_started
    .add("event_msg", "09:00:01.000", {"type": "user_message", "message": "Hello"}, day="2026-08-09")
    .add("response_item", "09:00:02.000", {"type": "message", "role": "assistant",
                                            "content": [{"type": "output_text", "text": "Hi."}]}, day="2026-08-09")
    .add("token_usage_record", "09:00:02.100", usage_rec("resp_a1", A, None, 100, 0, 5), day="2026-08-09")
    .add("event_msg", "09:00:02.200", {"type": "agent_message", "message": "Hi."}, day="2026-08-09"))

day = CODEX / "sessions" / "2026" / "08" / "10"
day.mkdir(parents=True, exist_ok=True)
(day / f"rollout-2026-08-10T11-00-00-{R}.jsonl").write_text(root.text())
(day / f"rollout-2026-08-10T11-10-01-{F}.jsonl").write_text(fork.text())
(day / f"rollout-2026-08-10T11-00-10-{G}.jsonl").write_text(guardian.text())
arch = CODEX / "archived_sessions"
arch.mkdir(parents=True, exist_ok=True)
try:
    from compression import zstd  # Python 3.14+
    data = zstd.compress(archived.text().encode())
except ImportError:
    import subprocess
    data = subprocess.run(["zstd", "-q", "-c"], input=archived.text().encode(),
                          capture_output=True, check=True).stdout
(arch / f"rollout-2026-08-09T09-00-00-{A}.jsonl.zst").write_bytes(data)

# ---------------------------------------------------------------------------
# Antigravity conversations (Antigravity 1.5.16): root + subagent + persisted step output
# ---------------------------------------------------------------------------

ANTIGRAVITY = ROOT.parent / "antigravity"
AG_ROOT = "a1b2c3d4-0000-4000-8000-000000000001"
AG_SUB = "a1b2c3d4-0000-4000-8000-000000000002"
AG_MODEL = "gemini-4-neon-high"
AG_SUB_MODEL = "gemini-4-hydrogen-medium"


def ag_lines(entries):
    return "".join(json.dumps(e) + "\n" for e in entries)


ag_root_steps = [
    {
        "step_index": 0,
        "source": "USER_EXPLICIT",
        "type": "USER_INPUT",
        "status": "DONE",
        "created_at": "2026-11-20T10:00:00Z",
        "content": "<USER_REQUEST>\nFix the retry helper\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nlocal time: 2026-11-20T10:00:00Z\n</ADDITIONAL_METADATA>",
    },
    {
        "step_index": 1,
        "source": "MODEL",
        "type": "PLANNER_RESPONSE",
        "status": "DONE",
        "created_at": "2026-11-20T10:00:01Z",
        "model": AG_MODEL,
        "input_tokens": 1200,
        "cache_read_tokens": 0,
        "output_tokens": 180,
        "thinking": "Read src/lib.rs first and check tests.",
        "tool_calls": [
            {"name": "read_file", "args": {"Path": f"{CWD}/src/lib.rs"}},
            {
                "name": "run_command",
                "args": {
                    "CommandLine": "sed -n '1,20p' src/lib.rs",
                    "WaitMsBeforeAsync": 5000,
                    "toolSummary": "Inspect top of lib.rs",
                },
            },
            {
                "name": "edit_file",
                "args": {
                    "Path": f"{CWD}/src/lib.rs",
                    "Target": "old_missing()",
                    "Replacement": "new_fn()",
                },
            },
        ],
    },
    {
        "step_index": 2,
        "source": "MODEL",
        "type": "GENERIC",
        "status": "DONE",
        "created_at": "2026-11-20T10:00:02Z",
        "content": "Created At: 2026-11-20T10:00:01Z\nCompleted At: 2026-11-20T10:00:02Z\nShowing lines 1-42 of 42\n1: pub fn retry() {}\n",
    },
    {
        "step_index": 3,
        "source": "MODEL",
        "type": "GENERIC",
        "status": "DONE",
        "created_at": "2026-11-20T10:00:02Z",
        "content": (
            "Created At: 2026-11-20T10:00:01Z\nCompleted At: 2026-11-20T10:00:03Z\n"
            "The tool's output was truncated due to being too long. "
            f"You can find the full output in a file at file:///home/dev/.gemini/antigravity/brain/{AG_ROOT}/.system_generated/steps/3/output.txt.\n\n"
            "Command exited with code 0.\n\nCommand output:\npub fn retry() {}\n"
        ),
    },
    {
        "step_index": 4,
        "source": "MODEL",
        "type": "GENERIC",
        "status": "ERROR",
        "created_at": "2026-11-20T10:00:03Z",
        "error": "target content not found in the file",
        "content": "Created At: 2026-11-20T10:00:02Z\nCompleted At: 2026-11-20T10:00:03Z\nEncountered error in step execution: target content not found in the file",
    },
    {
        "step_index": 5,
        "source": "MODEL",
        "type": "PLANNER_RESPONSE",
        "status": "DONE",
        "created_at": "2026-11-20T10:00:04Z",
        "model": AG_MODEL,
        "input_tokens": 400,
        "cache_read_tokens": 1200,
        "output_tokens": 150,
        "tool_calls": [
            {
                "name": "edit_file",
                "args": {
                    "Path": f"{CWD}/src/lib.rs",
                    "Target": "pub fn retry() {}",
                    "Replacement": "pub fn retry() -> bool { true }",
                },
            },
            {
                "name": "write_file",
                "args": {
                    "Path": f"{CWD}/docs/retry.md",
                    "Content": "# Retry\n",
                },
            },
            {
                "name": "invoke_subagent",
                "args": {
                    "TypeName": "research",
                    "Role": "Codebase Researcher",
                    "Prompt": "Verify callers of retry()",
                },
            },
        ],
    },
    {
        "step_index": 6,
        "source": "MODEL",
        "type": "GENERIC",
        "status": "DONE",
        "created_at": "2026-11-20T10:00:05Z",
        "content": f"Created At: 2026-11-20T10:00:04Z\nCompleted At: 2026-11-20T10:00:05Z\nMade 1 replacement in {CWD}/src/lib.rs.",
    },
    {
        "step_index": 7,
        "source": "MODEL",
        "type": "GENERIC",
        "status": "DONE",
        "created_at": "2026-11-20T10:00:05Z",
        "content": "Created At: 2026-11-20T10:00:04Z\nCompleted At: 2026-11-20T10:00:05Z\nCreated file.",
    },
    {
        "step_index": 8,
        "source": "MODEL",
        "type": "GENERIC",
        "status": "DONE",
        "created_at": "2026-11-20T10:00:05Z",
        "content": f"Created At: 2026-11-20T10:00:04Z\nCompleted At: 2026-11-20T10:00:05Z\nSubagent launched with conversationId: {AG_SUB}",
    },
    {
        "step_index": 9,
        "source": "SYSTEM",
        "type": "CHECKPOINT",
        "status": "DONE",
        "created_at": "2026-11-20T10:00:06Z",
        "input_tokens": 200,
        "cache_read_tokens": 1600,
        "output_tokens": 90,
        "content": "Compacted conversation state.",
    },
    {
        "step_index": 10,
        "source": "MODEL",
        "type": "PLANNER_RESPONSE",
        "status": "DONE",
        "created_at": "2026-11-20T10:00:07Z",
        "model": AG_MODEL,
        "input_tokens": 350,
        "cache_read_tokens": 0,
        "output_tokens": 40,
        "content": "Fixed the retry helper and documented it.",
    },
    {
        "step_index": 11,
        "source": "USER_EXPLICIT",
        "type": "USER_INPUT",
        "status": "DONE",
        "created_at": "2026-11-20T10:01:00Z",
        "content": "<USER_REQUEST>\n/status\n</USER_REQUEST>",
    },
    {
        "step_index": 12,
        "source": "MODEL",
        "type": "PLANNER_RESPONSE",
        "status": "DONE",
        "created_at": "2026-11-20T10:01:01Z",
        "model": AG_MODEL,
        "input_tokens": 50,
        "cache_read_tokens": 350,
        "output_tokens": 20,
        "content": "All green.",
    },
]

ag_sub_steps = [
    {
        "step_index": 0,
        "source": "SYSTEM",
        "type": "SYSTEM_MESSAGE",
        "status": "DONE",
        "created_at": "2026-11-20T10:00:05Z",
        "content": (
            "The following is a <SYSTEM_MESSAGE> not actually sent by the user.\n\n"
            "<SYSTEM_MESSAGE>\n"
            f"[Message] timestamp=2026-11-20T10:00:05Z sender={AG_ROOT}\n"
            "Verify callers of retry()\n"
            "</SYSTEM_MESSAGE>"
        ),
    },
    {
        "step_index": 1,
        "source": "MODEL",
        "type": "PLANNER_RESPONSE",
        "status": "DONE",
        "created_at": "2026-11-20T10:00:06Z",
        "model": AG_SUB_MODEL,
        "input_tokens": 800,
        "cache_read_tokens": 0,
        "output_tokens": 70,
        "tool_calls": [
            {
                "name": "read_file",
                "args": {"Path": f"{CWD}/src/main.rs", "StartLine": 1, "EndLine": 50},
            }
        ],
    },
    {
        "step_index": 2,
        "source": "MODEL",
        "type": "GENERIC",
        "status": "DONE",
        "created_at": "2026-11-20T10:00:07Z",
        "content": "Created At: 2026-11-20T10:00:06Z\nCompleted At: 2026-11-20T10:00:07Z\nPartial read (lines 1-50 of 120). Showing bytes 0-46080 of 50000.\n1: fn main() {}\n",
    },
    {
        "step_index": 3,
        "source": "MODEL",
        "type": "PLANNER_RESPONSE",
        "status": "DONE",
        "created_at": "2026-11-20T10:00:08Z",
        "model": AG_SUB_MODEL,
        "input_tokens": 300,
        "cache_read_tokens": 800,
        "output_tokens": 35,
        "content": "Callers look clean.",
    },
]

ag_root_logs = ANTIGRAVITY / "brain" / AG_ROOT / ".system_generated" / "logs"
ag_root_steps_dir = ANTIGRAVITY / "brain" / AG_ROOT / ".system_generated" / "steps" / "3"
ag_root_subs = ANTIGRAVITY / "brain" / AG_ROOT / ".system_generated" / "subagents"
ag_sub_logs = ANTIGRAVITY / "brain" / AG_SUB / ".system_generated" / "logs"
for d in (ag_root_logs, ag_root_steps_dir, ag_root_subs, ag_sub_logs):
    d.mkdir(parents=True, exist_ok=True)

(ag_root_logs / "transcript_full.jsonl").write_text(ag_lines(ag_root_steps))
(ag_root_logs / "transcript.jsonl").write_text(ag_lines(ag_root_steps[:1]))
(ag_root_steps_dir / "output.txt").write_text(
    "Command exited with code 0.\n\nCommand output:\npub fn retry() {}\n// full persisted output\n"
)
(ag_root_subs / f"{AG_SUB}.json").write_text(
    json.dumps(
        {
            "conversationId": AG_SUB,
            "subagentDescriptor": {
                "typeName": "research",
                "role": "Codebase Researcher",
            },
            "state": "SUBAGENT_STATE_ALIVE",
            "spawnStepIndex": 5,
            "workspaceUris": [f"file://{CWD}"],
        },
        indent=2,
    )
    + "\n"
)
(ag_sub_logs / "transcript_full.jsonl").write_text(ag_lines(ag_sub_steps))
