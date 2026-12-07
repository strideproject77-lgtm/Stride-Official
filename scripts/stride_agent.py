import json
import os
import subprocess
import sys
import time
from pathlib import Path
from urllib.parse import urlparse
import http.client

API_KEY = os.getenv("GEMINI_API_KEY")
STATUS_WEBHOOK = os.getenv("DISCORD_STATUS_WEBHOOK")
BRIDGE_URL = os.getenv("STRIDE_BRIDGE_URL", "").rstrip("/")
BRIDGE_SECRET = os.getenv("STRIDE_BRIDGE_SECRET")
ACTIVE_MODEL = os.getenv("GEMINI_MODEL", "gemini-3.5-flash-lite")
MAX_TIME_BUDGET = 5.6 * 60 * 60
REQUEST_TIMEOUT = 60
COMMAND_TIMEOUT = 20 * 60
MAX_PATCH_BYTES = 250_000
ALLOWED_ROOTS = (Path("runtime-rust/src"), Path("runtime-rust/tests"))


def run_command(args, timeout=COMMAND_TIMEOUT):
    return subprocess.run(
        args, capture_output=True, text=True, timeout=timeout, check=False
    )


def send_discord_log(content_text):
    if not STATUS_WEBHOOK:
        print(content_text)
        return
    try:
        parsed = urlparse(STATUS_WEBHOOK)
        if parsed.scheme != "https" or parsed.hostname != "discord.com":
            raise ValueError("Status webhook must use https://discord.com")
        connection = http.client.HTTPSConnection(
            parsed.hostname, timeout=REQUEST_TIMEOUT
        )
        payload = json.dumps({"content": content_text})
        connection.request(
            "POST", parsed.path, payload, {"Content-Type": "application/json"}
        )
        response = connection.getresponse()
        response.read()
        if response.status >= 300:
            print(f"Discord status webhook returned HTTP {response.status}")
        connection.close()
    except Exception as exc:
        print(f"Discord status logging failed: {exc}")


def poll_agent_control():
    global ACTIVE_MODEL
    if not BRIDGE_URL or not BRIDGE_SECRET:
        return {"paused": False, "stopped": False}
    parsed = urlparse(BRIDGE_URL)
    if parsed.scheme != "https" or not parsed.hostname:
        raise RuntimeError("STRIDE_BRIDGE_URL must be a valid HTTPS Worker origin")
    connection = http.client.HTTPSConnection(parsed.hostname, timeout=15)
    try:
        path = (parsed.path.rstrip("/") + "/agent/control") or "/agent/control"
        connection.request("GET", path, headers={"Authorization": f"Bearer {BRIDGE_SECRET}"})
        response = connection.getresponse()
        body = response.read().decode("utf-8")
    finally:
        connection.close()
    if response.status >= 300:
        raise RuntimeError(f"Discord bridge control poll returned HTTP {response.status}: {body[:300]}")
    control = json.loads(body)
    selected_model = control.get("model")
    if isinstance(selected_model, str) and selected_model.startswith("gemini-"):
        ACTIVE_MODEL = selected_model
    return control


def wait_for_agent_control():
    while True:
        control = poll_agent_control()
        if control.get("stopped"):
            return False
        if not control.get("paused"):
            return True
        send_discord_log(f"Stride worker paused at a safe checkpoint. Active model: {ACTIVE_MODEL}.")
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
            send_discord_log(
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
    if not all(key in patch for key in ("discord_status", "filepath", "code")):
        raise ValueError("AI response is missing required fields")
    if not isinstance(patch["discord_status"], str) or not patch["discord_status"].strip():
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
            "Autonomous writes are restricted to runtime-rust/src and runtime-rust/tests"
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
    send_discord_log(
        f"Stride autonomous worker started on main.\nObjective: {initial_intent}\n"
        "Writes are limited to runtime-rust Rust source/tests; cargo check and cargo test are required."
    )

    while time.time() - start_time < MAX_TIME_BUDGET:
        if not wait_for_agent_control():
            send_discord_log("Stride worker received a safe-stop command and is exiting.")
            return 0
        handoff = Path("STRIDE_HANDOFF.md")
        workspace_context = handoff.read_text(encoding="utf-8")[:30000] if handoff.exists() else ""
        prompt = f"""
You are the autonomous lead Rust systems engineer for Stride, an Android application
compatibility/runtime project. Implement one substantial, coherent, testable milestone
that improves real APK compatibility. Inspect existing code before proposing changes.
Do not create demos, placeholder implementations, fake success paths, or duplicate APIs.
Preserve existing behavior and add/update meaningful tests where practical.

Repository context:
{workspace_context}

Current task:
{override_instruction}

Hard constraints:
- Return exactly one JSON object with keys discord_status, filepath, code.
- filepath must be one Rust file under runtime-rust/src/ or runtime-rust/tests/.
- Return the complete contents of that one file, not a diff.
- Do not modify workflows, scripts, secrets, build configuration, or unrelated files.
- Do not claim tests passed; the runner will execute cargo check and cargo test.
- If the task cannot be implemented safely in one file, choose a smaller valid milestone.
JSON format:
{{"discord_status":"short implementation summary","filepath":"runtime-rust/src/example.rs","code":"complete Rust source"}}
"""
        try:
            raw = query_gemini_engine(prompt)
            patch = json.loads(raw)
            target = validate_patch(patch)

            status = run_command(["git", "status", "--porcelain", "--untracked-files=all"])
            if status.returncode != 0 or status.stdout.strip():
                raise RuntimeError("Workspace changed unexpectedly; stopping to protect main.")

            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(patch["code"], encoding="utf-8")

            passed, diagnostics = run_project_compilation_checks()
            if not passed:
                rollback_target(target)
                send_discord_log(
                    f"Validation failed; patch rolled back.\n{patch['discord_status']}\n"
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
                ["git", "commit", "-m", f"auto-patch: {patch['discord_status'][:120]}"]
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
                send_discord_log(
                    f"main advanced during worker execution; safely syncing before "
                    f"push (attempt {push_attempt + 1}/3)."
                )
                fetch = run_command(["git", "fetch", "origin", "main"])
                if fetch.returncode != 0:
                    break
                rebase = run_command(["git", "rebase", "origin/main"])
                if rebase.returncode != 0:
                    run_command(["git", "rebase", "--abort"])
                    send_discord_log(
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
                    send_discord_log(
                        "Push stopped safely: rebased main failed Rust validation; "
                        "remote was left untouched.\n" + details
                    )
                    return 1

            if push is None or push.returncode != 0:
                send_discord_log(
                    "Push to main still failed after three safe fetch/rebase attempts. "
                    "No force-push was attempted. Worker stopped.\n"
                    + (push.stderr[-2500:] if push else "No push attempt was made.")
                )
                return 1

            send_discord_log(
                f"Committed to main after cargo check and cargo test passed.\n"
                f"Milestone: {patch['discord_status']}\n{diagnostics}"
            )
            override_instruction = (
                "Continue with the next highest-priority compatibility milestone. "
                "Inspect the updated repository and avoid repeating completed work."
            )
            time.sleep(45)
        except Exception as exc:
            message = str(exc)
            send_discord_log(f"Worker iteration failed safely: {message[:700]}")
            if message.startswith("Gemini API returned HTTP 4"):
                send_discord_log(
                    "Worker stopped because Gemini rejected the request (HTTP 4xx). "
                    "Fix the API configuration before starting another run."
                )
                return 1
            time.sleep(45)

    send_discord_log("Stride autonomous worker reached its configured execution window.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
