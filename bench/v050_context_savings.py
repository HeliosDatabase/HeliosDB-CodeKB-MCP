#!/usr/bin/env python3
"""Clean-room context-window savings benchmark comparing Raw, v0.4.1, and v0.5.0.

Generates 12 deterministic synthetic developer workloads inside a temporary
workspace (zero external fixtures), exercises the compiled `heliosdb-codekb-mcp`
binary over HTTP MCP and native `hook` CLI, and measures exact UTF-8 bytes
returned to the model plus hook wall-clock latency (p50 / p95).
"""

from __future__ import annotations

import argparse
import json
import os
import socket
import statistics
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path


def pick_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def wait_port(port: int, timeout_s: float = 15.0) -> None:
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                return
        except OSError:
            time.sleep(0.05)
    raise RuntimeError(f"server port {port} did not open within {timeout_s}s")


def rpc(port: int, method: str, params: dict) -> dict:
    payload = json.dumps(
        {"jsonrpc": "2.0", "id": 1, "method": method, "params": params}
    ).encode("utf-8")
    req = urllib.request.Request(
        f"http://127.0.0.1:{port}/mcp",
        data=payload,
        headers={
            "Content-Type": "application/json",
            "MCP-Protocol-Version": "2026-07-28",
            "Mcp-Method": method,
        },
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=30) as resp:
        return json.loads(resp.read().decode("utf-8"))


def call_tool(port: int, name: str, args: dict, session_id: str) -> dict:
    return rpc(
        port,
        "tools/call",
        {"name": name, "arguments": args, "_meta": {"sessionId": session_id}},
    )


def run_hook(binary: str, agent: str, ctx_dir: Path, payload: dict) -> tuple[float, str]:
    raw = json.dumps(payload).encode("utf-8")
    t0 = time.perf_counter()
    proc = subprocess.run(
        [binary, "hook", "--agent", agent, "--context-dir", str(ctx_dir)],
        input=raw,
        capture_output=True,
        check=True,
        timeout=10,
    )
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    return elapsed_ms, proc.stdout.decode("utf-8")


def generate_workloads(ws: Path) -> dict[str, Path]:
    files: dict[str, Path] = {}

    # 1. Large 65 KB Rust source file
    rust_lines = [
        f"pub fn handler_{i:04d}(x: i64) -> i64 {{ let y = x + {i}; y * 2 }}\n"
        for i in range(960)
    ]
    rust_lines[480] = "pub fn critical_token_budget_router(tokens: usize) -> bool { tokens <= 4096 }\n"
    p = ws / "large_router.rs"
    p.write_text("".join(rust_lines), encoding="utf-8")
    files["large_rs"] = p

    # 2. 50 KB nginx-style access log
    log_lines = []
    for i in range(580):
        status = 500 if i % 29 == 0 else (404 if i % 17 == 0 else 200)
        log_lines.append(
            f'10.0.{i % 10}.{i % 250} - - [27/Dec/2026:04:{i % 60:02d}:00 +0000] "GET /api/v1/items/{i} HTTP/1.1" {status} {120 + i * 3} {15 + (i % 90)}ms\n'
        )
    p = ws / "access.log"
    p.write_text("".join(log_lines), encoding="utf-8")
    files["access_log"] = p

    # 3. 85 KB analytics CSV
    csv_lines = ["id,timestamp,user_id,action,duration_ms,status,region,agent\n"]
    for i in range(1100):
        st = "error" if i % 25 == 0 else "ok"
        csv_lines.append(
            f"{i},2026-12-27T04:{i % 60:02d}:00Z,user_{i % 80},query_graph,{40 + (i % 500)},{st},eu-west-1,codekb-agent/0.5.0-benchmark-row-{i:04d}\n"
        )
    p = ws / "analytics.csv"
    p.write_text("".join(csv_lines), encoding="utf-8")
    files["analytics_csv"] = p

    # 4. 180 KB JSON API issues array
    issues = []
    for i in range(180):
        issues.append(
            {
                "id": 10000 + i,
                "state": "open" if i % 3 != 0 else "closed",
                "title": f"Issue {i}: optimize segment compaction latency in shard {i % 12}",
                "labels": ["perf" if i % 5 == 0 else "bug", f"area-{i % 6}"],
                "body": ("Detailed repro steps and trace output for benchmarking JSON payload reduction. " * 11)
                + (f" NEEDLE_COMPACT_RACE_{i}" if i == 117 else ""),
            }
        )
    p = ws / "issues.json"
    p.write_text(json.dumps(issues), encoding="utf-8")
    files["issues_json"] = p

    # 5. 40 KB cargo test output
    test_lines = [
        f"test module_{i // 10}::case_{i:04d}_verifies_invariant ... ok\n"
        for i in range(680)
    ]
    test_lines.append("test parser::unicode_boundary_regression ... FAILED\n")
    test_lines.append("thread 'parser::unicode_boundary_regression' panicked at src/parser.rs:214:9: index out of bounds\n")
    p = ws / "cargo_test.log"
    p.write_text("".join(test_lines), encoding="utf-8")
    files["cargo_test"] = p

    # 6. 120 KB git log
    git_lines = [
        f"{i:08x} 2026-12-{(i % 27) + 1:02d} dev feat(core): update index shard planner and verify metrics batch {i:04d}\n"
        for i in range(1350)
    ]
    p = ws / "git_log.txt"
    p.write_text("".join(git_lines), encoding="utf-8")
    files["git_log"] = p

    # 7. 160 KB HTML API reference page
    html_sections = [
        f"<section><h2>Endpoint /v1/resource/{i}</h2><p>{'Reference documentation describing parameters, pagination, caching, and response status codes. ' * 8}</p><pre><code>GET /v1/resource/{i}?limit=50</code></pre></section>\n"
        for i in range(190)
    ]
    html_sections[95] = "<section><h2>Token Budget Header</h2><p>Pass X-CodeKB-Budget: 4096 to cap response excerpts losslessly.</p></section>\n"
    p = ws / "api_docs.html"
    p.write_text(f"<html><head><title>API Ref</title><script>var noise = 1;</script></head><body><h1>API Reference</h1>{''.join(html_sections)}</body></html>", encoding="utf-8")
    files["api_html"] = p

    # 8. Small 1.2 KB control file
    p = ws / "small_config.toml"
    p.write_text("[service]\nname = \"demo\"\n" + ("# small config comment line\n" * 42), encoding="utf-8")
    files["small_file"] = p

    return files


def reduction(saved: int, raw: int) -> float:
    return 0.0 if raw <= 0 else round((saved / raw) * 100.0, 1)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True, help="Path to compiled heliosdb-codekb-mcp binary")
    ap.add_argument("--out", required=True, help="Output JSON report path")
    ap.add_argument("--md", required=True, help="Output Markdown summary path")
    args = ap.parse_args()

    binary = args.bin
    with tempfile.TemporaryDirectory(prefix="codekb-v050-bench-") as tmp:
        root = Path(tmp)
        ws = root / "workspace"
        kb = root / "kb"
        xdg_cfg = root / "config"
        xdg_data = root / "data"
        ctx_dir = root / "ctx"
        for d in (ws, kb, xdg_cfg, xdg_data, ctx_dir):
            d.mkdir(parents=True, exist_ok=True)

        files = generate_workloads(ws)
        env = os.environ.copy()
        env.update(
            {
                "XDG_CONFIG_HOME": str(xdg_cfg),
                "XDG_DATA_HOME": str(xdg_data),
                "HELIOS_CONTEXT_DIR": str(ctx_dir),
            }
        )

        subprocess.run(
            [binary, "init", "--source", str(ws), "--mode", "hybrid", "--kb", str(kb), "--ingest"],
            env=env,
            check=True,
            capture_output=True,
        )

        port = pick_port()
        proc = subprocess.Popen(
            [binary, "serve", "--source", str(ws), "--http", f"127.0.0.1:{port}"],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            wait_port(port)
            sid = "bench-v050"
            rows: list[dict] = []

            def add_row(name: str, mode: str, raw_b: int, v041_b: int, v050_b: int, note: str) -> None:
                rows.append(
                    {
                        "workload": name,
                        "mechanism": mode,
                        "raw_bytes": raw_b,
                        "v041_bytes": v041_b,
                        "v050_bytes": v050_b,
                        "v041_reduction_pct": reduction(raw_b - v041_b, raw_b),
                        "v050_reduction_pct": reduction(raw_b - v050_b, raw_b),
                        "note": note,
                    }
                )

            # 1. Large Rust source file: v0.4.1 uses bounded lookup_file_or_doc; v0.5.0 keeps it + sandbox
            raw_rs = files["large_rs"].stat().st_size
            def_resp = call_tool(port, "get_symbol_definition", {"name": "critical_token_budget_router"}, sid)
            def_bytes = len(def_resp["result"]["content"][0]["text"].encode("utf-8"))
            sb_rs = call_tool(
                port,
                "run_sandbox",
                {
                    "language": "python",
                    "file": "large_router.rs",
                    "code": "import os; t=open(os.environ['CODEKB_FILE']).read().splitlines(); print(f'lines={len(t)}'); print('\\n'.join(l for l in t if 'critical_token_budget_router' in l))",
                },
                sid,
            )
            add_row(
                "Large Rust source (65 KB)",
                "get_symbol_definition / run_sandbox",
                raw_rs,
                def_bytes,
                sb_rs["result"]["structuredContent"]["returned_bytes"],
                "Both avoid raw Read; v0.5.0 also handles arbitrary analysis",
            )

            # 2. Access log: v0.4.1 had no sandbox (raw Read/Bash)
            raw_log = files["access_log"].stat().st_size
            sb_log = call_tool(
                port,
                "run_sandbox",
                {
                    "language": "python",
                    "file": "access.log",
                    "code": "import os, collections; lines=open(os.environ['CODEKB_FILE']).read().splitlines(); c=collections.Counter(l.split()[8] for l in lines); print(f'requests={len(lines)} statuses={dict(c)}')",
                },
                sid,
            )
            add_row(
                "Access log (50 KB)",
                "run_sandbox(file=...)",
                raw_log,
                raw_log,
                sb_log["result"]["structuredContent"]["returned_bytes"],
                "Summary stats printed; raw log never enters context",
            )

            # 3. Analytics CSV
            raw_csv = files["analytics_csv"].stat().st_size
            sb_csv = call_tool(
                port,
                "run_sandbox",
                {
                    "language": "python",
                    "file": "analytics.csv",
                    "code": "import os, csv, collections; rows=list(csv.DictReader(open(os.environ['CODEKB_FILE']))); st=collections.Counter(r['status'] for r in rows); avg=sum(int(r['duration_ms']) for r in rows)/len(rows); print(f'rows={len(rows)} avg_ms={avg:.1f} status={dict(st)}')",
                },
                sid,
            )
            add_row(
                "Analytics CSV (85 KB)",
                "run_sandbox(file=...)",
                raw_csv,
                raw_csv,
                sb_csv["result"]["structuredContent"]["returned_bytes"],
                "Aggregated counts & avg latency in sandbox",
            )

            # 4. Large JSON API array
            raw_json = files["issues_json"].stat().st_size
            idx_j = call_tool(port, "index_content", {"path": "issues.json"}, sid)
            h_j = idx_j["result"]["structuredContent"]["source_handle"]
            srch_j = call_tool(port, "search_context", {"queries": ["NEEDLE_COMPACT_RACE_117"], "source": h_j, "scope": "session"}, sid)
            add_row(
                "JSON API issues (180 KB)",
                "index_content + search_context",
                raw_json,
                raw_json,
                len(srch_j["result"]["structuredContent"]["text"].encode("utf-8")),
                "Structured JSON-row search returns matching object only",
            )

            # 5. Cargo test output
            raw_test = files["cargo_test"].stat().st_size
            sb_test = call_tool(
                port,
                "run_sandbox",
                {
                    "language": "python",
                    "file": "cargo_test.log",
                    "code": "import os; lines=open(os.environ['CODEKB_FILE']).read().splitlines(); ok=sum('... ok' in l for l in lines); bad=[l for l in lines if 'FAILED' in l or 'panicked' in l]; print(f'passed={ok} failed={len(bad)}'); print('\\n'.join(bad))",
                },
                sid,
            )
            add_row(
                "Cargo test log (40 KB)",
                "run_sandbox(file=...)",
                raw_test,
                raw_test,
                sb_test["result"]["structuredContent"]["returned_bytes"],
                "Only failure lines returned",
            )

            # 6. Git log
            raw_git = files["git_log"].stat().st_size
            sb_git = call_tool(
                port,
                "run_sandbox",
                {
                    "language": "python",
                    "file": "git_log.txt",
                    "code": "import os; lines=open(os.environ['CODEKB_FILE']).read().splitlines(); print(f'commits={len(lines)} latest={lines[0][:60]}')",
                },
                sid,
            )
            add_row(
                "Git log (120 KB)",
                "run_sandbox(file=...)",
                raw_git,
                raw_git,
                sb_git["result"]["structuredContent"]["returned_bytes"],
                "Commit count & head printed",
            )

            # 7. HTML API reference page
            raw_html = files["api_html"].stat().st_size
            idx_h = call_tool(port, "index_content", {"path": "api_docs.html"}, sid)
            h_html = idx_h["result"]["structuredContent"]["source_handle"]
            srch_h = call_tool(port, "search_context", {"queries": ["X-CodeKB-Budget"], "source": h_html, "scope": "session"}, sid)
            add_row(
                "HTML API docs (160 KB)",
                "index_content + search_context",
                raw_html,
                raw_html,
                len(srch_h["result"]["structuredContent"]["text"].encode("utf-8")),
                "Stripped to readable Markdown + targeted section hit",
            )

            # 8. Multi-command batch diagnostic run
            raw_batch = raw_log + raw_test + raw_git
            bt = call_tool(
                port,
                "batch_execute",
                {
                    "commands": [
                        "cat access.log",
                        "cat cargo_test.log",
                        "cat git_log.txt",
                    ],
                    "queries": ["FAILED parser", "500"],
                },
                sid,
            )
            add_row(
                "3-command batch (210 KB)",
                "batch_execute",
                raw_batch,
                raw_batch,
                bt["result"]["structuredContent"]["returned_bytes"],
                "Combined output indexed losslessly; deduped queries",
            )

            # 9. PostToolUse build output replace (hook)
            raw_post = raw_test * 3
            post_text = files["cargo_test"].read_text(encoding="utf-8") * 3
            _, post_out = run_hook(
                binary,
                "claude-code",
                ctx_dir,
                {
                    "hook_event_name": "PostToolUse",
                    "session_id": sid,
                    "cwd": str(ws),
                    "tool_name": "Bash",
                    "tool_input": {"command": "cargo test --workspace"},
                    "tool_response": {"stdout": post_text, "stderr": "", "interrupted": False},
                },
            )
            post_json = json.loads(post_out)
            rep_b = len(post_json["hookSpecificOutput"]["updatedToolOutput"]["stdout"].encode("utf-8"))
            add_row(
                "PostToolUse replace (120 KB)",
                "hook PostToolUse",
                raw_post,
                raw_post,
                rep_b,
                "Lossless auto-index + BM25 excerpt + handle",
            )

            # 10. PreToolUse Read redirect (hook)
            _, pre_out = run_hook(
                binary,
                "claude-code",
                ctx_dir,
                {
                    "hook_event_name": "PreToolUse",
                    "session_id": sid,
                    "cwd": str(ws),
                    "tool_name": "Read",
                    "tool_input": {"file_path": str(files["large_rs"])},
                },
            )
            add_row(
                "PreToolUse Read deny (65 KB)",
                "hook PreToolUse",
                raw_rs,
                raw_rs,
                len(pre_out.encode("utf-8")),
                "Steers agent to CodeKB/sandbox before Read dumps body",
            )

            # 11. Small file honest control case (allow pass-through)
            raw_small = files["small_file"].stat().st_size
            _, small_out = run_hook(
                binary,
                "claude-code",
                ctx_dir,
                {
                    "hook_event_name": "PreToolUse",
                    "session_id": sid,
                    "cwd": str(ws),
                    "tool_name": "Read",
                    "tool_input": {"file_path": str(files["small_file"])},
                },
            )
            small_v050 = raw_small if small_out.strip() == "" else len(small_out.encode("utf-8"))
            add_row(
                "Small config control (1.2 KB)",
                "hook allow (passthrough)",
                raw_small,
                raw_small,
                small_v050,
                "Intentionally allowed whole; no overhead",
            )

            # 12. 45-turn session compaction continuity
            comp_sid = "bench-compact"
            raw_session_b = 0
            for turn in range(45):
                body = f"turn {turn:02d}: investigated subsystem {turn % 7} logs and updated plan notes. " * 6
                raw_session_b += len(body.encode("utf-8"))
                run_hook(
                    binary,
                    "claude-code",
                    ctx_dir,
                    {
                        "hook_event_name": "UserPromptSubmit",
                        "session_id": comp_sid,
                        "cwd": str(ws),
                        "prompt": body,
                    },
                )
            _, comp_out = run_hook(
                binary,
                "claude-code",
                ctx_dir,
                {
                    "hook_event_name": "SessionStart",
                    "session_id": comp_sid,
                    "source": "compact",
                    "cwd": str(ws),
                },
            )
            comp_state = json.loads(comp_out)["hookSpecificOutput"]["additionalContext"]
            add_row(
                "45-turn compaction state",
                "SessionStart(compact)",
                raw_session_b,
                raw_session_b,
                len(comp_state.encode("utf-8")),
                "Deterministic priority-decayed block <= 2048 B",
            )

            # Hook latency benchmark (20 runs)
            latencies = []
            for _ in range(20):
                ms, _ = run_hook(
                    binary,
                    "claude-code",
                    ctx_dir,
                    {
                        "hook_event_name": "PreToolUse",
                        "session_id": sid,
                        "cwd": str(ws),
                        "tool_name": "Read",
                        "tool_input": {"file_path": str(files["small_file"])},
                    },
                )
                latencies.append(ms)
            latencies.sort()
            p50 = round(statistics.median(latencies), 2)
            p95 = round(latencies[min(len(latencies) - 1, int(len(latencies) * 0.95))], 2)

            total_raw = sum(r["raw_bytes"] for r in rows)
            total_v041 = sum(r["v041_bytes"] for r in rows)
            total_v050 = sum(r["v050_bytes"] for r in rows)

            summary = {
                "totals": {
                    "raw_bytes": total_raw,
                    "v041_bytes": total_v041,
                    "v050_bytes": total_v050,
                    "v041_reduction_pct": reduction(total_raw - total_v041, total_raw),
                    "v050_reduction_pct": reduction(total_raw - total_v050, total_raw),
                    "est_tokens_saved_vs_raw": (total_raw - total_v050) // 4,
                    "est_tokens_saved_vs_v041": (total_v041 - total_v050) // 4,
                },
                "hook_latency_ms": {"runs": 20, "p50": p50, "p95": p95},
                "workloads": rows,
            }

            Path(args.out).write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")

            md_lines = [
                "# v0.5.0 vs v0.4.1 Context-Window Savings Benchmark",
                "",
                "| Workload | Mechanism | Raw (B) | v0.4.1 (B) | v0.5.0 (B) | v0.4.1 Saved | v0.5.0 Saved |",
                "|---|---|---:|---:|---:|---:|---:|",
            ]
            for r in rows:
                md_lines.append(
                    f"| {r['workload']} | `{r['mechanism']}` | {r['raw_bytes']:,} | {r['v041_bytes']:,} | {r['v050_bytes']:,} | {r['v041_reduction_pct']:.1f}% | **{r['v050_reduction_pct']:.1f}%** |"
                )
            md_lines.extend(
                [
                    f"| **TOTAL (12 workloads)** | — | **{total_raw:,}** | **{total_v041:,}** | **{total_v050:,}** | **{summary['totals']['v041_reduction_pct']:.1f}%** | **{summary['totals']['v050_reduction_pct']:.1f}%** |",
                    "",
                    f"- Estimated tokens saved vs raw (at ~4 B/tok): **~{summary['totals']['est_tokens_saved_vs_raw']:,} tokens**",
                    f"- Estimated tokens saved vs v0.4.1 (at ~4 B/tok): **~{summary['totals']['est_tokens_saved_vs_v041']:,} tokens**",
                    f"- Native Rust `hook --agent claude-code` latency (20 runs): **p50 = {p50} ms**, **p95 = {p95} ms**",
                ]
            )
            Path(args.md).write_text("\n".join(md_lines) + "\n", encoding="utf-8")
            print("\n".join(md_lines))
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
