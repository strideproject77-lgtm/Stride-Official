import http.client
import json
import os
import subprocess
import sys
import time
from pathlib import Path
import urllib.request
import urllib.error

API_KEY = os.getenv("GEMINI_API_KEY")
GITHUB_TOKEN = os.getenv("GITHUB_TOKEN")
GITHUB_REPOSITORY = os.getenv("GITHUB_REPOSITORY")
CONTROL_ISSUE = os.getenv("STRIDE_CONTROL_ISSUE")
LAST_COMMENT_ID = int(os.getenv("STRIDE_START_COMMENT_ID", "0") or "0")
ACTIVE_MODEL = os.getenv("GEMINI_MODEL", "gemini-4-hydrogen")
AGENT_PAUSED = False
AGENT_STOPPED = False
PENDING_TASKS = []
MAX_TIME_BUDGET = 5.6 * 60 * 60
REQUEST_TIMEOUT = 60
COMMAND_TIMEOUT = 20 * 60
MAX_PATCH_BYTES = 250_000
ALLOWED_ROOTS = (Path("runtime-rust/crates"), Path("runtime-rust/src"), Path("runtime-rust/tests"))


def run_command(args, timeout=COMMAND_TIMEOUT):
    return subprocess.run(
        args, capture_output=True, text=True, timeout=timeout, check=False
    )


def github_api(method, path, payload=None):
    if not GITHUB_TOKEN or not GITHUB_REPOSITORY:
        raise RuntimeError("GitHub chat API credentials are unavailable.")
    data = json.dumps(payload).encode("utf-8") if payload is not None else None
    request = urllib.request.Request(
        "https://api.github.com" + path,
        data=data,
        method=method,
        headers={
            "Authorization": f"Bearer {GITHUB_TOKEN}",
            "Accept": "application/vnd.github+json",
            "X-GitHub-Api-Version": "2022-11-28",
            "Content-Type": "application/json",
        },
    )
    try:
        with urllib.request.urlopen(request, timeout=20) as response:
            raw = response.read()
            return json.loads(raw) if raw else None
    except urllib.error.HTTPError as exc:
        detail = exc.read().decode("utf-8", "replace")[:500]
        raise RuntimeError(f"GitHub API HTTP {exc.code}: {detail}")


def send_status(content_text):
    if not CONTROL_ISSUE:
        print(content_text)
        return
    try:
        github_api(
            "POST",
            f"/repos/{GITHUB_REPOSITORY}/issues/{CONTROL_ISSUE}/comments",
            {"body": content_text[:60000]},
        )
    except Exception as exc:
        print(f"GitHub Control Room status update failed: {exc}")


def poll_agent_control():
    global ACTIVE_MODEL, LAST_COMMENT_ID, AGENT_PAUSED, AGENT_STOPPED, PENDING_TASKS
    if not CONTROL_ISSUE or not GITHUB_TOKEN:
        return {"paused": False, "stopped": False}
    comments = github_api(
        "GET",
        f"/repos/{GITHUB_REPOSITORY}/issues/{CONTROL_ISSUE}/comments?per_page=100&sort=created&direction=desc",
    ) or []
    for item in reversed(comments):
        comment_id = int(item.get("id", 0))
        if comment_id <= LAST_COMMENT_ID:
            continue
        LAST_COMMENT_ID = max(LAST_COMMENT_ID, comment_id)
        association = item.get("author_association", "")
        if association not in ("OWNER", "MEMBER", "COLLABORATOR"):
            continue
        body = (item.get("body") or "").strip()
        if not body.lower().startswith("/stride "):
            continue
        parts = body.split(maxsplit=2)
        command = parts[1].lower() if len(parts) > 1 else ""
        argument = parts[2].strip() if len(parts) > 2 else ""
        if command == "pause":
            AGENT_PAUSED = True
            send_status("Stride Agent paused at a safe checkpoint.")
        elif command == "resume":
            AGENT_PAUSED = False
            AGENT_STOPPED = False
            send_status("Stride Agent resumed.")
        elif command == "stop":
            AGENT_STOPPED = True
            AGENT_PAUSED = False
            send_status("Stride Agent will stop at this safe checkpoint.")
        elif command == "model" and argument.startswith("gemini-"):
            ACTIVE_MODEL = argument.split()[0]
            send_status(f"Active worker switched to Gemini model: {ACTIVE_MODEL}")
        elif command == "task" and argument:
            PENDING_TASKS.append(argument)
            send_status(f"Additional task queued for this active worker: {argument[:500]}")
    return {"paused": AGENT_PAUSED, "stopped": AGENT_STOPPED}


def wait_for_agent_control():
    while True:
        control = poll_agent_control()
        if control.get("stopped"):
            return False
        if not control.get("paused"):
            return True
        send_status(f"Stride worker paused. Active Gemini model: {ACTIVE_MODEL}.")
        time.sleep(15)


def query_gemini_engine(orchestration_prompt):
    payload = json.dumps({
        "contents": [{"parts": [{"text": orchestration_prompt}]}],
        "generationConfig": {
            "temperature": 0.2,
            "responseMimeType": "application/json"
        }
    })
    path = f"/v1beta/models/{ACTIVE_MODEL}:generateContent?key={API_KEY}"
    retryable_statuses = {429, 500, 502, 503, 504}
    max_attempts = 5

    for attempt in range(max_attempts):
        connection = http.client.HTTPSConnection(
            "generativelanguage.googleapis.com", timeout=REQUEST_TIMEOUT
        )
        try:
            connection.request(
                "POST", path, payload, {"Content-Type": "application/json"}
            )
            response = connection.getresponse()
            response_text = response.read().decode("utf-8")
            retry_after = response.getheader("Retry-After")
            status_code = response.status
        finally:
            connection.close()

        if status_code < 300:
            envelope = json.loads(response_text)
            candidates = envelope.get("candidates") or []
            if not candidates:
                raise RuntimeError(
                    f"Gemini returned no candidates: {json.dumps(envelope)[:2000]}"
                )
            return candidates[0]["content"]["parts"][0]["text"]

        # Capacity spikes and rate limits are transient; retry with bounded backoff.
        if status_code in retryable_statuses and attempt < max_attempts - 1:
            try:
                delay = float(retry_after) if retry_after else 15 * (2 ** attempt)
            except ValueError:
                delay = 15 * (2 ** attempt)
            delay = min(max(delay, 5), 180)
            send_status(
                f"Gemini temporarily unavailable (HTTP {status_code}); "
                f"retry {attempt + 1}/{max_attempts - 1} in {int(delay)}s."
            )
            time.sleep(delay)
            continue

        # Avoid forwarding large HTML error pages to Discord.
        try:
            error_payload = json.loads(response_text)
            error_message = (
                error_payload.get("error", {}).get("message")
                or error_payload.get("message")
                or f"HTTP {status_code}"
            )
        except (json.JSONDecodeError, AttributeError):
            error_message = f"HTTP {status_code}; response was not JSON"
        raise RuntimeError(
            f"Gemini API returned HTTP {status_code}: {error_message[:500]}"
        )

    raise RuntimeError("Gemini request exhausted its bounded retry attempts.")


def validate_patch(patch):
    if not isinstance(patch, dict):
        raise ValueError("AI response must be a JSON object")
    if not all(key in patch for key in ("summary", "filepath", "code")):
        raise ValueError("AI response is missing required fields")
    if not isinstance(patch["summary"], str) or not patch["summary"].strip():
        raise ValueError("Patch status must be a non-empty string")
    if not isinstance(patch["filepath"], str) or not isinstance(patch["code"], str):
        raise ValueError("Patch filepath and code must be strings")
    if not patch["code"].strip():
        raise ValueError("Refusing to write an empty source file")
    if len(patch["code"].encode("utf-8")) > MAX_PATCH_BYTES:
        raise ValueError(f"Patch exceeds the {MAX_PATCH_BYTES}-byte safety limit")

    raw_path = Path(patch["filepath"])
    if raw_path.is_absolute() or ".." in raw_path.parts:
        raise ValueError("Absolute paths and parent traversal are forbidden")
    if raw_path.suffix != ".rs":
        raise ValueError("Autonomous writes are restricted to Rust source files")
    if not any(raw_path.is_relative_to(root) for root in ALLOWED_ROOTS):
        raise ValueError(
            "Autonomous writes are restricted to runtime-rust/crates, runtime-rust/src, and runtime-rust/tests"
        )

    resolved = raw_path.resolve()
    if not any(resolved.is_relative_to(root.resolve()) for root in ALLOWED_ROOTS):
        raise ValueError("Resolved target escapes the allowed source directories")
    if raw_path.is_symlink():
        raise ValueError("Refusing to overwrite a symbolic link")
    return raw_path


def rollback_target(target):
    tracked = run_command(["git", "ls-files", "--error-unmatch", "--", str(target)])
    if tracked.returncode == 0:
        run_command(["git", "restore", "--source=HEAD", "--", str(target)])
    elif target.exists():
        target.unlink()
    parent = target.parent
    while parent != Path(".") and parent.exists():
        try:
            parent.rmdir()
        except OSError:
            break
        parent = parent.parent


def run_project_compilation_checks():
    checks = [
        ["git", "diff", "--check"],
        ["cargo", "check", "--manifest-path", "runtime-rust/Cargo.toml"],
        ["cargo", "test", "--manifest-path", "runtime-rust/Cargo.toml", "--no-fail-fast"],
    ]
    diagnostics = []
    for command in checks:
        try:
            result = run_command(command)
        except subprocess.TimeoutExpired:
            return False, f"Timed out after {COMMAND_TIMEOUT}s: {' '.join(command)}"
        output = (result.stdout + "\n" + result.stderr).strip()
        if result.returncode != 0:
            diagnostics.append(
                f"$ {' '.join(command)}\nExit code: {result.returncode}\n{output[-12000:]}"
            )
            return False, "\n\n".join(diagnostics)
        diagnostics.append(f"PASS: {' '.join(command)}")
    return True, "\n".join(diagnostics)


def dispatch_continuation():
    """Queue another bounded Actions run without losing pending Control Room commands."""
    control = poll_agent_control()
    if control.get("stopped") or AGENT_STOPPED:
        send_status("Worker stopped at a safe checkpoint; no continuation queued.")
        return False
    if control.get("paused") or AGENT_PAUSED:
        send_status(
            "Stride paused at a safe checkpoint. No continuation was queued. "
            "You can issue /stride task or /stride model, then /stride resume."
        )
        return False
    if not CONTROL_ISSUE:
        send_status("Continuation unavailable: Control Room issue is not configured.")
        return False

    queued_tasks = list(PENDING_TASKS)
    continuation_task = (
        "Continue STRIDE_HANDOFF.md strictly in order. Fully JIT first; do not "
        "implement JIT-less until real-device JIT acceptance passes. Resume from "
        "the latest validated main checkpoint, use real third-party APKs, and "
        "continue until /stride pause or /stride stop."
    )
    if queued_tasks:
        continuation_task += "\\n\\nQueued Control Room tasks to execute in order:\\n- "
        continuation_task += "\\n- ".join(queued_tasks)

    github_api("POST", f"/repos/{GITHUB_REPOSITORY}/dispatches", {
        "event_type": "stride_github_task",
        "client_payload": {
            "issue_number": int(CONTROL_ISSUE),
            "comment_id": LAST_COMMENT_ID,
            "task": continuation_task,
            "model": ACTIVE_MODEL,
        },
    })
    send_status(
        "Automatic continuation queued on main. Processed command IDs were preserved; "
        "/stride pause and /stride stop remain available."
    )
    return True


def main():
    if not API_KEY:
        print("Missing required GEMINI_API_KEY repository secret.")
        return 1

    branch = run_command(["git", "branch", "--show-current"])
    if branch.returncode != 0 or branch.stdout.strip() != "main":
        print("Safety stop: autonomous worker may only run on main.")
        return 1

    initial_status = run_command(["git", "status", "--porcelain", "--untracked-files=all"])
    if initial_status.returncode != 0 or initial_status.stdout.strip():
        print("Safety stop: checkout is not clean; refusing to touch existing changes.")
        print(initial_status.stdout)
        return 1

    start_time = time.time()
    initial_intent = os.getenv(
        "ISSUE_TITLE", "Autonomous Stride architecture improvement"
    )
    initial_details = os.getenv(
        "ISSUE_BODY", "Inspect the repository and implement the next safe, testable milestone."
    )
    override_instruction = (
        f"Initial objective: {initial_intent}\nDetails: {initial_details}"
    )
    send_status(
        f"Stride autonomous worker started on main.\nObjective: {initial_intent}\n"
        "Writes are limited to runtime-rust Rust source/tests; cargo check and cargo test are required."
    )

    while time.time() - start_time < MAX_TIME_BUDGET:
        if not wait_for_agent_control():
            send_status("Stride worker received a safe-stop command and is exiting.")
            return 0
        if PENDING_TASKS:
            override_instruction = "Control Room queued task: " + PENDING_TASKS.pop(0)
            send_status("Starting queued Control Room task: " + override_instruction[:700])
        handoff = Path("STRIDE_HANDOFF.md")
        workspace_context = handoff.read_text(encoding="utf-8")[:30000] if handoff.exists() else ""
        prompt = f"""
You are the autonomous lead Rust systems engineer for Stride. Implement substantial real APK compatibility milestones. Inspect code first.
MANDATORY ROADMAP ORDER:
- JIT FIRST. No JIT-less implementation until Fully JIT passes real-device acceptance.
- Fully JIT: real DEX execution/compilation, ARM64/ARM32 execution, executable code cache/invalidation, ELF loading and REL/RELA/RELR relocations, symbol/dependency resolution, ABI/JNI/Bionic, Android framework, threads/memory/exceptions, graphics/audio/touch/input/storage/lifecycle.
- Test real third-party APKs in order: 2048, Hill Climb Racing, Dr Driving, Subway Surfers, Beach Buggy Racing 2. Record exact APK/build/package/ABI/device/iOS, launch and sustained gameplay, rendering/input/audio, missing APIs, fatal errors and logs.
- JIT gate: 2048 plus multiple materially different games must remain playable in real-device sessions, with rendering/touch verified, audio checked where applicable, and no fatal runtime failures. CI/unit tests alone do not pass.
- ONLY AFTER the gate passes, implement JIT-less for the same app matrix, then close framework/graphics/audio/input/storage/thread/lifecycle gaps and optimize.
- Expand compatibility by measured tiers; never claim universal support without a tested matrix.
- Main only, no extra branches, no force-push, no demos/placeholders/fake success. Use substantial coherent batches and report aggregate additions/deletions.
Do not create demos, placeholder implementations, fake success paths, or duplicate APIs.
Preserve existing behavior and add/update meaningful tests where practical.

Repository context:
{workspace_context}

Current task:
{override_instruction}

Hard constraints:
- Return exactly one JSON object with keys summary, filepath, code.
- filepath must be one Rust file under runtime-rust/crates/*/src/, runtime-rust/src/, or runtime-rust/tests/.
- Return the complete contents of that one file, not a diff.
- Do not modify workflows, scripts, secrets, build configuration, or unrelated files.
- Do not claim tests passed; the runner will execute cargo check and cargo test.
- If the task cannot be implemented safely in one file, choose a smaller valid milestone.
JSON format:
{{"summary":"short implementation summary","filepath":"runtime-rust/src/example.rs","code":"complete Rust source"}}
"""
        try:
            raw = query_gemini_engine(prompt)
            patch = json.loads(raw)
            target = validate_patch(patch)

            status = run_command(["git", "status", "--porcelain", "--untracked-files=all"])
            if status.returncode != 0 or status.stdout.strip():
                raise RuntimeError("Workspace changed unexpectedly; stopping to protect main.")

            previous_code = target.read_text(encoding="utf-8") if target.exists() else None
            if previous_code == patch["code"]:
                raise ValueError(
                    "No-op implementation rejected: the proposed file is byte-for-byte "
                    "unchanged. Select the next concrete missing JIT milestone; do not "
                    "create a commit that only claims progress."
                )

            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(patch["code"], encoding="utf-8")

            passed, diagnostics = run_project_compilation_checks()
            if not passed:
                rollback_target(target)
                send_status(
                    f"Validation failed; patch rolled back.\n{patch['summary']}\n"
                    f"{diagnostics[-5000:]}"
                )
                override_instruction = (
                    "Repair the previous attempted milestone. It was rolled back and "
                    "must be regenerated as a complete single-file implementation.\n"
                    + diagnostics[-10000:]
                )
                time.sleep(30)
                continue

            staged = run_command(["git", "add", "--", str(target)])
            if staged.returncode != 0:
                rollback_target(target)
                raise RuntimeError(staged.stderr[-4000:])
            staged_names = run_command(["git", "diff", "--cached", "--name-only"])
            if staged_names.returncode != 0 or staged_names.stdout.strip().splitlines() != [str(target)]:
                run_command(["git", "reset", "--", str(target)])
                rollback_target(target)
                raise RuntimeError("Safety stop: staged file list did not match the validated target.")

            run_command(["git", "config", "user.name", "Stride Cloud Engineer"])
            run_command(["git", "config", "user.email", "engineer@stride.internal"])
            commit = run_command(
                ["git", "commit", "-m", f"auto-patch: {patch['summary'][:120]}"]
            )
            if commit.returncode != 0:
                rollback_target(target)
                raise RuntimeError(commit.stderr[-4000:])

            push = None
            for push_attempt in range(3):
                push = run_command(["git", "push", "origin", "HEAD:main"])
                if push.returncode == 0:
                    break

                # Another main-branch writer may have advanced origin after checkout.
                # Rebase only; never force-push or overwrite remote work.
                send_status(
                    f"main advanced during worker execution; safely syncing before "
                    f"push (attempt {push_attempt + 1}/3)."
                )
                fetch = run_command(["git", "fetch", "origin", "main"])
                if fetch.returncode != 0:
                    break
                rebase = run_command(["git", "rebase", "origin/main"])
                if rebase.returncode != 0:
                    run_command(["git", "rebase", "--abort"])
                    send_status(
                        "Push stopped safely: the local Rust patch conflicts with newer "
                        "main changes. No force-push was attempted.\n"
                        + rebase.stderr[-2500:]
                    )
                    return 1

                # Remote commits may change dependencies or runtime code; validate
                # the rebased tree again before publishing it.
                check = run_command(
                    ["cargo", "check", "--manifest-path", "runtime-rust/Cargo.toml"],
                    timeout=COMMAND_TIMEOUT,
                )
                tests = run_command(
                    ["cargo", "test", "--manifest-path", "runtime-rust/Cargo.toml", "--no-fail-fast"],
                    timeout=COMMAND_TIMEOUT,
                ) if check.returncode == 0 else None
                if check.returncode != 0 or tests is None or tests.returncode != 0:
                    run_command(["git", "rebase", "--abort"])
                    details = (check.stderr + (tests.stderr if tests else ""))[-3500:]
                    send_status(
                        "Push stopped safely: rebased main failed Rust validation; "
                        "remote was left untouched.\n" + details
                    )
                    return 1

            if push is None or push.returncode != 0:
                send_status(
                    "Push to main still failed after three safe fetch/rebase attempts. "
                    "No force-push was attempted. Worker stopped.\n"
                    + (push.stderr[-2500:] if push else "No push attempt was made.")
                )
                return 1

            send_status(
                f"Committed to main after cargo check and cargo test passed.\n"
                f"Milestone: {patch['summary']}\n{diagnostics}"
            )
            override_instruction = (
                "Continue with the next highest-priority compatibility milestone. "
                "Inspect the updated repository and avoid repeating completed work."
            )
            time.sleep(45)
        except Exception as exc:
            message = str(exc)
            send_status(f"Worker iteration failed safely: {message[:700]}")
            override_instruction = (
                "The previous attempt did not produce a valid new implementation. "
                "Do not repeat it. Inspect the current source and choose the next "
                "concrete, non-duplicate Fully JIT blocker. Never submit unchanged "
                "source or claim real-device success without evidence. Failure: "
                + message[:5000]
            )
            if message.startswith("Gemini API returned HTTP 4"):
                send_status(
                    "Worker stopped because Gemini rejected the request (HTTP 4xx). "
                    "Fix the API configuration before starting another run."
                )
                return 1
            time.sleep(45)

    control = poll_agent_control()
    if control.get("stopped"):
        send_status("Worker stopped by /stride stop; no continuation queued.")
        return 0
    dispatch_continuation()
    return 0


if __name__ == "__main__":
    sys.exit(main())
