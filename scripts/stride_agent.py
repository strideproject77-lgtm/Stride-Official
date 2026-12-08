import http.client
import json
import os
import subprocess
import sys
import time
import urllib.request
import urllib.error
from pathlib import Path

API_KEY = os.getenv("GEMINI_API_KEY")
CODECRAFT_API_KEY = os.getenv("CODECRAFT_API_KEY")
LLM_PROVIDER = os.getenv("LLM_PROVIDER", "codecraft").strip().lower()
CODECRAFT_BASE_URL = os.getenv("CODECRAFT_BASE_URL", "https://www.codecraftapi.com/v1").rstrip("/")
_CODECRAFT_VERIFIED_MODELS = None
CODECRAFT_MODEL = os.getenv("CODECRAFT_MODEL", "claude-opus-5.5").strip()
_DAHL_DISCOVERED_MODEL = None
TOKEN = os.getenv("GITHUB_TOKEN")
REPO = os.getenv("GITHUB_REPOSITORY")
ISSUE = os.getenv("STRIDE_CONTROL_ISSUE")
LAST_ID = int(os.getenv("STRIDE_START_COMMENT_ID", "0") or "0")
MODEL = os.getenv("GEMINI_MODEL", "gemini-4-hydrogen").strip() or "gemini-4-hydrogen"
PAUSED = False
STOPPED = False
TASKS = []
BUDGET = 5.6 * 60 * 60
TIMEOUT = 20 * 60
MAX_FILES = 24
MAX_BYTES = 350_000
ROOTS = (Path("runtime-rust/crates"),)
MAX_BATCH_TOTAL_BYTES = 1_800_000
PROMPT = Path("scripts/STRIDE_AGENT_PROMPT.md")


def run(args, timeout=TIMEOUT):
    return subprocess.run(args, capture_output=True, text=True, timeout=timeout, check=False)


def api(method, path, payload=None):
    if not TOKEN or not REPO:
        raise RuntimeError("GitHub API credentials unavailable.")
    data = json.dumps(payload).encode() if payload is not None else None
    req = urllib.request.Request(
        "https://api.github.com" + path, data=data, method=method,
        headers={"Authorization": f"Bearer {TOKEN}", "Accept": "application/vnd.github+json",
                 "X-GitHub-Api-Version": "2022-11-28", "Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=20) as response:
            raw = response.read()
            return json.loads(raw) if raw else None
    except urllib.error.HTTPError as exc:
        raise RuntimeError(f"GitHub API HTTP {exc.code}: {exc.read().decode('utf-8','replace')[:500]}")


def status(message):
    if not ISSUE:
        print(message)
        return
    try:
        api("POST", f"/repos/{REPO}/issues/{ISSUE}/comments", {"body": message[:60000]})
    except Exception as exc:
        print(f"Status update failed: {exc}")


def poll():
    global LAST_ID, MODEL, PAUSED, STOPPED, TASKS
    if not ISSUE or not TOKEN:
        return
    comments = api("GET", f"/repos/{REPO}/issues/{ISSUE}/comments?per_page=100&sort=created&direction=desc") or []
    for item in reversed(comments):
        cid = int(item.get("id", 0))
        if cid <= LAST_ID:
            continue
        LAST_ID = max(LAST_ID, cid)
        if item.get("author_association") not in ("OWNER", "MEMBER", "COLLABORATOR"):
            continue
        body = (item.get("body") or "").strip()
        if not body.lower().startswith("/stride "):
            continue
        parts = body.split(maxsplit=2)
        cmd = parts[1].lower() if len(parts) > 1 else ""
        arg = parts[2].strip() if len(parts) > 2 else ""
        if cmd == "pause":
            PAUSED = True
            status("Agent paused at safe checkpoint.")
        elif cmd == "resume":
            PAUSED = False
            STOPPED = False
            status("Agent resumed.")
        elif cmd == "stop":
            STOPPED = True
            PAUSED = False
            status("Agent will stop at safe checkpoint.")
        elif cmd == "task" and arg:
            TASKS.append(arg)
            status("Task queued: " + arg[:500])


def wait_control():
    while True:
        poll()
        if STOPPED:
            return False
        if not PAUSED:
            return True
        time.sleep(15)


def discover_dahl_model():
    global _DAHL_DISCOVERED_MODEL
    if DAHL_MODEL:
        return DAHL_MODEL
    if _DAHL_DISCOVERED_MODEL:
        return _DAHL_DISCOVERED_MODEL
    request = urllib.request.Request(DAHL_BASE_URL + "/models", headers={"Accept": "application/json"})
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            catalog = json.loads(response.read().decode("utf-8"))
    except Exception as exc:
        raise RuntimeError(f"Dahl model discovery failed: {exc}")
    models = catalog.get("data", []) if isinstance(catalog, dict) else []
    candidates = [item.get("id", "") for item in models if isinstance(item, dict) and "deepseek" in item.get("id", "").lower() and "v4" in item.get("id", "").lower() and "flash" in item.get("id", "").lower()]
    if not candidates:
        available = ", ".join(item.get("id", "") for item in models[:30] if isinstance(item, dict))
        raise RuntimeError("Dahl currently lists no DeepSeek V4 Flash model. Available IDs: " + available)
    _DAHL_DISCOVERED_MODEL = candidates[0]
    return _DAHL_DISCOVERED_MODEL

def _extract_dahl_text(data):
    """Normalize common OpenAI-compatible completion payload variants."""
    if not isinstance(data, dict):
        raise RuntimeError("Dahl returned a non-object response.")
    choices = data.get("choices") or []
    if choices and isinstance(choices[0], dict):
        choice = choices[0]
        message = choice.get("message") or {}
        content = message.get("content") if isinstance(message, dict) else None
        if isinstance(content, str) and content.strip():
            return content
        if isinstance(content, list):
            parts = []
            for part in content:
                if isinstance(part, str):
                    parts.append(part)
                elif isinstance(part, dict) and isinstance(part.get("text"), str):
                    parts.append(part["text"])
            joined = "\\n".join(part for part in parts if part.strip())
            if joined.strip():
                return joined
        text_value = choice.get("text")
        if isinstance(text_value, str) and text_value.strip():
            return text_value
        # Some OpenAI-compatible reasoning models place their user-facing
        # completion in a separate field; accept it only as a last resort.
        for key in ("final", "output_text"):
            value = message.get(key) if isinstance(message, dict) else None
            if isinstance(value, str) and value.strip():
                return value
        finish = choice.get("finish_reason") or "unknown"
        message_keys = sorted(message.keys()) if isinstance(message, dict) else []
        raise RuntimeError(
            "Dahl completion has no usable message.content "
            f"(finish_reason={finish}, message_fields={message_keys}, response_fields={sorted(data.keys())})."
        )
    output_text = data.get("output_text")
    if isinstance(output_text, str) and output_text.strip():
        return output_text
    raise RuntimeError(
        "Dahl returned no completion choices "
        f"(response_fields={sorted(data.keys())})."
    )


def _dahl_retry_after(headers, fallback):
    value = headers.get("Retry-After") if headers else None
    try:
        return max(0.0, float(value)) if value is not None else float(fallback)
    except (TypeError, ValueError):
        return float(fallback)


def _dahl_error_details(detail):
    try:
        data = json.loads(detail)
    except (TypeError, ValueError):
        data = {}
    if not isinstance(data, dict):
        return "", str(detail)
    error = data.get("error", {})
    if isinstance(error, dict):
        code = str(error.get("code") or error.get("type") or "").lower()
        message = str(error.get("message") or detail)
    else:
        code = str(data.get("code") or data.get("type") or "").lower()
        message = str(error or data.get("message") or detail)
    return code, message


def _is_dahl_capacity_error(code, message):
    text = (str(code) + " " + str(message)).lower().replace("-", "_")
    return (
        "model_concurrency" in text
        or "concurrency capacity" in text
        or "at concurrency" in text
        or "concurrency limit" in text
        or "model is busy" in text
    )


def _verify_codecraft_model():
    """Verify endpoint reachability, key scope, and exact configured model once."""
    global _CODECRAFT_VERIFIED_MODELS
    if _CODECRAFT_VERIFIED_MODELS is not None:
        return
    request = urllib.request.Request(
        CODECRAFT_BASE_URL + "/models",
        method="GET",
        headers={
            "Authorization": "Bearer " + CODECRAFT_API_KEY,
            "Accept": "application/json",
            "User-Agent": "Stride-Autonomous-Agent/1.0",
        },
    )
    try:
        with urllib.request.urlopen(request, timeout=45) as response:
            raw = response.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as exc:
        detail = exc.read().decode("utf-8", "replace")[:1600]
        if "text/html" in (exc.headers.get("Content-Type", "") or "").lower() or "<html" in detail.lower():
            raise RuntimeError(
                f"CodeCraft API preflight received an HTML/Cloudflare response (HTTP {exc.code}) "
                f"from {CODECRAFT_BASE_URL}/models. This is not a normal API-key JSON error. "
                "The provider edge is blocking this request; check the provider's API hostname/service. "
                "Response preview: " + detail[:300]
            )
        code, message = _dahl_error_details(detail)
        if exc.code == 403 and ("insufficient_scope" in code or "scope" in message.lower()):
            raise RuntimeError(
                "CodeCraft API key lacks models:read scope for /models. Enable models:read and "
                "inference scopes in the CodeCraft dashboard. " + message[:500]
            )
        raise RuntimeError(f"CodeCraft /models preflight failed (HTTP {exc.code}): {message[:700]}")
    except (urllib.error.URLError, TimeoutError) as exc:
        raise RuntimeError(f"CodeCraft /models preflight connection failed at {CODECRAFT_BASE_URL}: {exc}")
    if not raw.strip():
        raise RuntimeError("CodeCraft /models preflight returned an empty response.")
    try:
        data = json.loads(raw)
    except json.JSONDecodeError as exc:
        raise RuntimeError(
            f"CodeCraft /models returned invalid JSON; endpoint={CODECRAFT_BASE_URL}/models; "
            f"response preview={raw[:300]!r}"
        ) from exc
    entries = data.get("data", []) if isinstance(data, dict) else []
    available = sorted({
        item.get("id") for item in entries
        if isinstance(item, dict) and isinstance(item.get("id"), str)
    })
    if not available:
        raise RuntimeError("CodeCraft /models returned no usable model IDs; refusing completion request.")
    if CODECRAFT_MODEL not in available:
        raise RuntimeError(
            f"Configured CodeCraft model '{CODECRAFT_MODEL}' is not available to this key. "
            f"Exact IDs returned by /models: {', '.join(available[:50])}"
        )
    _CODECRAFT_VERIFIED_MODELS = available
    status(
        f"CodeCraft API preflight passed: /models reachable and configured model "
        f"'{CODECRAFT_MODEL}' is listed."
    )


def ask_codecraft(prompt):
    if not CODECRAFT_API_KEY:
        raise RuntimeError("Missing CODECRAFT_API_KEY GitHub Actions secret.")
    _verify_codecraft_model()

    # Use exactly one configured model. No fallback chain.
    model = CODECRAFT_MODEL
    messages = [
        {"role": "system", "content": "Return only one valid JSON object. Do not use markdown fences or commentary. Follow the requested schema exactly."},
        {"role": "user", "content": prompt},
    ]
    last_error = None
    for attempt in range(4):
        payload = {"model": model, "messages": messages, "temperature": 0.1, "max_tokens": 16000, "stream": False}
        request = urllib.request.Request(
            CODECRAFT_BASE_URL + "/chat/completions",
            data=json.dumps(payload).encode("utf-8"),
            method="POST",
            headers={"Authorization": "Bearer " + CODECRAFT_API_KEY, "Content-Type": "application/json", "Accept": "application/json", "User-Agent": "Stride-Autonomous-Agent/1.0"},
        )
        try:
            with urllib.request.urlopen(request, timeout=240) as response:
                raw = response.read().decode("utf-8", "replace")
            if not raw.strip():
                raise RuntimeError("CodeCraft returned an empty HTTP response body.")
            return _extract_dahl_text(json.loads(raw))
        except urllib.error.HTTPError as exc:
            detail = exc.read().decode("utf-8", "replace")[:1200]
            error_code, error_message = _dahl_error_details(detail)
            last_error = f"{model}: HTTP {exc.code}: {error_message}"
            if exc.code == 429 and _is_dahl_capacity_error(error_code, error_message):
                delay = _dahl_retry_after(exc.headers, 30)
                if attempt < 3 and delay <= 120:
                    status(f"CodeCraft model {model} is at concurrency capacity; waiting {int(delay)} seconds before retry {attempt + 2}/4. No fallback model will be used.")
                    time.sleep(max(5, delay))
                    continue
                raise RuntimeError(
                    f"CodeCraft model {model} remains at concurrency capacity after bounded retries. "
                    "Worker is stopping safely; this is a provider admission/capacity limit, not a runtime build failure. "
                    + last_error
                )
            if exc.code in (429, 500, 502, 503, 504) and attempt < 3:
                delay = _dahl_retry_after(exc.headers, 8 * (2 ** attempt))
                time.sleep(min(max(delay, 5), 90))
                continue
            raise RuntimeError(last_error)
        except (urllib.error.URLError, TimeoutError) as exc:
            last_error = f"{model}: CodeCraft connection failed: {exc}"
            if attempt < 3:
                time.sleep(min(8 * (2 ** attempt), 45))
                continue
        except (json.JSONDecodeError, UnicodeError, RuntimeError) as exc:
            last_error = f"{model}: invalid or empty completion: {exc}"
            if attempt < 3:
                time.sleep(min(5 * (2 ** attempt), 30))
    raise RuntimeError(f"CodeCraft model {model} request failed after four bounded attempts. {last_error or 'Unknown provider response.'}")

def ask_model(prompt):
    if LLM_PROVIDER == "codecraft":
        return ask_codecraft(prompt)
    if LLM_PROVIDER != "gemini":
        raise RuntimeError(f"Unsupported LLM_PROVIDER: {LLM_PROVIDER}")
    if not API_KEY:
        raise RuntimeError("Missing GEMINI_API_KEY.")
    payload = json.dumps({"contents": [{"parts": [{"text": prompt}]}], "generationConfig": {"temperature": 0.15, "responseMimeType": "application/json"}})
    path = f"/v1beta/models/{MODEL}:generateContent?key={API_KEY}"
    for attempt in range(5):
        conn = http.client.HTTPSConnection("generativelanguage.googleapis.com", timeout=90)
        try:
            conn.request("POST", path, payload, {"Content-Type": "application/json"})
            response = conn.getresponse()
            body = response.read().decode("utf-8")
            code = response.status
            retry_after = response.getheader("Retry-After")
        finally:
            conn.close()
        if code < 300:
            candidates = json.loads(body).get("candidates") or []
            if not candidates:
                raise RuntimeError("Gemini returned no candidates.")
            return candidates[0]["content"]["parts"][0]["text"]
        detail = json.loads(body).get("error", {}).get("message", body) if body else f"HTTP {code}"
        lowered = str(detail).lower()
        if code == 429 and ("per day" in lowered or "daily" in lowered or "free_tier_requests" in lowered or "quota exceeded" in lowered):
            raise RuntimeError(f"Gemini daily quota exhausted for model {MODEL}: {str(detail)[:500]}")
        if code in (429, 500, 502, 503, 504) and attempt < 4:
            try:
                delay = float(retry_after) if retry_after else 15 * (2 ** attempt)
            except (TypeError, ValueError):
                delay = 15 * (2 ** attempt)
            time.sleep(min(max(delay, 5), 180))
            continue
        raise RuntimeError(f"Gemini API returned {code}: {str(detail)[:500]}")
    raise RuntimeError("Gemini retry budget exhausted.")

def parse_batch(raw):
    raw = raw.strip()
    if raw.startswith("```"):
        raw = raw.split("\n", 1)[1].rsplit("```", 1)[0].strip()
    batch = json.loads(raw)
    files = batch.get("files") if isinstance(batch, dict) else None
    if not isinstance(batch.get("summary"), str) or not batch["summary"].strip():
        raise ValueError("Batch summary missing.")
    if not isinstance(files, list) or not files or len(files) > MAX_FILES:
        raise ValueError(f"Batch must contain 1 to {MAX_FILES} files (received {len(files) if isinstance(files, list) else 0}).")
    result, seen = [], set()
    for item in files:
        name, code = item.get("filepath"), item.get("code")
        if not isinstance(name, str) or not isinstance(code, str) or not code.strip():
            raise ValueError("Each file requires filepath and complete source code.")
        path = Path(name)
        if path.is_absolute() or ".." in path.parts or path.suffix != ".rs":
            raise ValueError(f"Unsafe target: {name}")
        if not any(path.is_relative_to(root) for root in ROOTS):
            raise ValueError(f"Target outside runtime-rust/crates: {name}")
        parts = path.parts
        if len(parts) < 5 or parts[0] != "runtime-rust" or parts[1] != "crates" or parts[3] not in ("src", "tests"):
            raise ValueError(f"Only workspace crate src/tests files are allowed: {name}")
        if not (Path("runtime-rust/crates") / parts[2] / "Cargo.toml").is_file():
            raise ValueError(f"Target crate is not a workspace crate: {name}")
        if not any(path.resolve().is_relative_to(root.resolve()) for root in ROOTS):
            raise ValueError(f"Resolved target escapes runtime-rust/crates: {name}")
        if any(parent.is_symlink() for parent in (path, *path.parents) if parent.exists()):
            raise ValueError(f"Symlink path rejected: {name}")
        if name in seen:
            raise ValueError(f"Duplicate target: {name}")
        encoded = code.encode("utf-8")
        if len(encoded) > MAX_BYTES:
            raise ValueError(f"File too large: {name}")
        seen.add(name)
        result.append((path, encoded))
    if sum(len(content) for _, content in result) > MAX_BATCH_TOTAL_BYTES:
        raise ValueError(f"Batch exceeds {MAX_BATCH_TOTAL_BYTES}-byte total safety limit")
    return batch, result


def validate():
    for command in (
        ["git", "diff", "--check"],
        ["cargo", "check", "--manifest-path", "runtime-rust/Cargo.toml"],
        ["cargo", "test", "--manifest-path", "runtime-rust/Cargo.toml", "--no-fail-fast"],
    ):
        result = run(command)
        if result.returncode:
            return False, f"$ {' '.join(command)}\n{(result.stdout + result.stderr)[-14000:]}"
    return True, "git diff --check, cargo check, cargo test: PASS"


def restore(snapshot):
    for path, content in snapshot.items():
        if content is None:
            if path.exists():
                path.unlink()
        else:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(content)


def continue_run():
    poll()
    if STOPPED or PAUSED or not ISSUE:
        return
    queued = list(TASKS)
    task = ("Continue the next highest-impact JIT-less interpreter/runtime milestone. "
            "Read STRIDE_HANDOFF.md and scripts/STRIDE_AGENT_PROMPT.md, inspect main, "
            "implement a coherent multi-file Rust batch, and validate it. Do not claim "
            "JIT or real-device compatibility without evidence.")
    if queued:
        task += "\nQueued tasks:\n- " + "\n- ".join(queued)
    api("POST", f"/repos/{REPO}/dispatches", {"event_type": "stride_github_task",
        "client_payload": {"issue_number": int(ISSUE), "comment_id": LAST_ID, "task": task, "model": MODEL}})
    status("Automatic continuation queued on main.")


def main():
    if LLM_PROVIDER == "codecraft" and not CODECRAFT_API_KEY:
        print("Missing CODECRAFT_API_KEY.")
        return 1
    if LLM_PROVIDER == "gemini" and not API_KEY:
        print("Missing GEMINI_API_KEY.")
        return 1
    if LLM_PROVIDER not in ("codecraft", "gemini"):
        print(f"Unsupported LLM_PROVIDER: {LLM_PROVIDER}")
        return 1
    branch = run(["git", "branch", "--show-current"])
    clean = run(["git", "status", "--porcelain", "--untracked-files=all"])
    if branch.returncode or branch.stdout.strip() != "main" or clean.returncode or clean.stdout.strip():
        print("Safety stop: worker requires a clean main checkout.")
        return 1
    if not PROMPT.is_file():
        print(f"Missing required prompt: {PROMPT}")
        return 1

    consecutive_failures = 0
    validation_failures = 0
    started = time.time()
    objective = os.getenv("ISSUE_TITLE", "Autonomous Stride runtime improvement")
    task = f"Initial objective: {objective}\n{os.getenv('ISSUE_BODY', '')}"
    selected_model = CODECRAFT_MODEL if LLM_PROVIDER == "codecraft" else MODEL
    status(f"Stride multi-file autonomous worker started on main. Provider: {LLM_PROVIDER}; Model: {selected_model}. Objective: {objective}")
    while time.time() - started < BUDGET:
        if not wait_control():
            status("Worker stopped safely.")
            return 0
        if TASKS:
            task = "Control Room task: " + TASKS.pop(0)
        handoff = Path("STRIDE_HANDOFF.md")
        context = handoff.read_text(encoding="utf-8")[:40000] if handoff.exists() else ""
        instructions = PROMPT.read_text(encoding="utf-8")
        prompt = (instructions + "\n\nHANDOFF CONTEXT:\n" + context +
                  "\n\nCURRENT TASK:\n" + task +
                  '\n\nReturn only JSON: {"summary":"...","files":[{"filepath":"runtime-rust/...rs","code":"complete file"}],"validation_notes":"...","next_focus":"..."}.')
        snapshot = {}
        try:
            batch, files = parse_batch(ask_model(prompt))
            current = run(["git", "status", "--porcelain", "--untracked-files=all"])
            if current.returncode or current.stdout.strip():
                raise RuntimeError("Workspace changed unexpectedly.")
            for path, _ in files:
                snapshot[path] = path.read_bytes() if path.exists() else None
            changed = []
            for path, content in files:
                if snapshot[path] == content:
                    continue
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(content)
                changed.append(str(path))
            if not changed:
                raise ValueError("No-op batch rejected: all proposed files are unchanged.")
            passed, report = validate()
            if not passed:
                restore(snapshot)
                validation_failures += 1
                status(f"Batch rolled back after validation failure ({validation_failures}/3): {batch['summary']}\n{report[-8000:]}")
                task = "Fix the failed batch using these diagnostics; the previous batch was fully rolled back.\n" + report[-10000:]
                if validation_failures >= 3:
                    status("Worker stopped after three consecutive validation failures. No unvalidated changes were committed.")
                    return 1
                time.sleep(30)
                continue
            staged = run(["git", "add", "--", *changed])
            names = run(["git", "diff", "--cached", "--name-only"])
            staged_names = sorted(names.stdout.strip().splitlines()) if names.returncode == 0 else []
            if staged.returncode or names.returncode or staged_names != sorted(changed):
                run(["git", "reset", "--"])
                restore(snapshot)
                raise RuntimeError("Staged files did not exactly match validated batch.")
            run(["git", "config", "user.name", "Stride Cloud Engineer"])
            run(["git", "config", "user.email", "engineer@stride.internal"])
            commit = run(["git", "commit", "-m", f"auto-batch: {batch['summary'][:110]}"])
            if commit.returncode:
                restore(snapshot)
                raise RuntimeError(commit.stderr[-4000:])
            pushed = False
            for attempt in range(3):
                push = run(["git", "push", "origin", "HEAD:main"])
                if push.returncode == 0:
                    pushed = True
                    break
                fetch = run(["git", "fetch", "origin", "main"])
                if fetch.returncode:
                    break
                rebase = run(["git", "rebase", "origin/main"])
                if rebase.returncode:
                    run(["git", "rebase", "--abort"])
                    status("Push stopped safely due to rebase conflict; no force-push.")
                    return 1
                passed, report = validate()
                if not passed:
                    run(["git", "rebase", "--abort"])
                    status("Rebased main failed validation; remote unchanged.\n" + report[-5000:])
                    return 1
            if not pushed:
                status("Push to main failed after safe retries; no force-push attempted.")
                return 1
            stat = run(["git", "show", "--format=", "--numstat", "HEAD"])
            added = removed = 0
            for line in stat.stdout.splitlines():
                cols = line.split("\t")
                if len(cols) >= 2 and cols[0].isdigit() and cols[1].isdigit():
                    added += int(cols[0])
                    removed += int(cols[1])
            consecutive_failures = 0
            validation_failures = 0
            status(f"Validated batch committed to main.\n{batch['summary']}\nFiles: {len(changed)} | +{added} / -{removed}\n{report}\nNext: {batch.get('next_focus', '')[:1200]}")
            task = "Continue with the next highest-impact JIT-less runtime compatibility milestone. Inspect updated main and avoid repeating completed work."
            time.sleep(45)
        except Exception as exc:
            if "daily quota exhausted" in str(exc).lower():
                status(f"Worker paused because the configured Gemini model has exhausted its daily quota. No source files were changed by this failed iteration. Model: {MODEL}. Details: {str(exc)[:900]}")
                return 1
            if snapshot:
                run(["git", "reset", "--"])
                restore(snapshot)
            consecutive_failures += 1
            status(f"Worker iteration failed safely ({consecutive_failures}/4): {str(exc)[:1000]}")
            if "concurrency capacity" in str(exc).lower() or consecutive_failures >= 4:
                status("Worker stopped after provider-capacity failure or four consecutive failed iterations. It will not remain active without producing commits.")
                return 1
            task = "Inspect the last failure and current source, then choose a different concrete JIT-less runtime blocker. Do not submit unchanged files. Failure: " + str(exc)[:5000]
            time.sleep(45)
    continue_run()
    return 0


if __name__ == "__main__":
    sys.exit(main())
