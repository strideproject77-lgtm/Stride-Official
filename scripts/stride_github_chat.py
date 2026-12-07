#!/usr/bin/env python3
"""GitHub Issues chat command router for the Stride autonomous agent."""
import json
import os
import re
import subprocess
import sys
import urllib.error
import urllib.parse
import urllib.request

API = "https://api.github.com"
TOKEN = os.environ["GITHUB_TOKEN"]
REPOSITORY = os.environ["GITHUB_REPOSITORY"]
EVENT_PATH = os.environ["GITHUB_EVENT_PATH"]
DEFAULT_MODEL = os.getenv("GEMINI_MODEL", "gemini-3.5-flash-lite")
MODEL_RE = re.compile(r"^gemini-[a-zA-Z0-9._-]{2,80}$")


def request(method, path, payload=None):
    data = json.dumps(payload).encode() if payload is not None else None
    req = urllib.request.Request(
        API + path,
        data=data,
        method=method,
        headers={
            "Authorization": "Bearer " + TOKEN,
            "Accept": "application/vnd.github+json",
            "X-GitHub-Api-Version": "2022-11-28",
            "Content-Type": "application/json",
        },
    )
    try:
        with urllib.request.urlopen(req, timeout=25) as response:
            raw = response.read()
            return json.loads(raw) if raw else None
    except urllib.error.HTTPError as exc:
        detail = exc.read().decode("utf-8", "replace")[:600]
        raise RuntimeError("GitHub API HTTP %s: %s" % (exc.code, detail))


def comment(issue_number, body):
    request("POST", "/repos/%s/issues/%s/comments" % (REPOSITORY, issue_number), {"body": body[:60000]})


def get_variable(name):
    try:
        return request("GET", "/repos/%s/actions/variables/%s" % (REPOSITORY, name)).get("value")
    except RuntimeError as exc:
        if "HTTP 404" in str(exc):
            return None
        raise


def set_variable(name, value):
    path = "/repos/%s/actions/variables/%s" % (REPOSITORY, name)
    payload = {"name": name, "value": value}
    try:
        request("PATCH", path, {"value": value})
    except RuntimeError as exc:
        if "HTTP 404" not in str(exc):
            raise
        request("POST", "/repos/%s/actions/variables" % REPOSITORY, payload)


def validate_model(model):
    if not MODEL_RE.fullmatch(model):
        raise ValueError("Model ID format invalid. Expected a Gemini model ID.")
    key = os.getenv("GEMINI_API_KEY")
    if not key:
        raise RuntimeError("GEMINI_API_KEY secret is unavailable; cannot validate model.")
    url = "https://generativelanguage.googleapis.com/v1beta/models/%s?key=%s" % (
        urllib.parse.quote(model, safe=""),
        urllib.parse.quote(key, safe=""),
    )
    req = urllib.request.Request(url, headers={"Accept": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=20) as response:
            info = json.loads(response.read())
    except urllib.error.HTTPError as exc:
        detail = exc.read().decode("utf-8", "replace")[:350]
        raise ValueError("Gemini rejected model ID (%s): %s" % (exc.code, detail))
    methods = info.get("supportedGenerationMethods", [])
    if "generateContent" not in methods:
        raise ValueError("This Gemini model does not support generateContent.")
    return info.get("displayName") or model


def active_worker_exists(current_run_id):
    result = request(
        "GET",
        "/repos/%s/actions/workflows/stride-auto-agent.yml/runs?status=in_progress&per_page=50"
        % REPOSITORY,
    )
    return any(str(run.get("id")) != str(current_run_id) for run in result.get("workflow_runs", []))


def main():
    with open(EVENT_PATH, encoding="utf-8") as stream:
        event = json.load(stream)
    issue = event.get("issue") or {}
    comment_data = event.get("comment") or {}
    issue_number = issue.get("number")
    body = (comment_data.get("body") or "").strip()
    actor = comment_data.get("user") or {}
    association = comment_data.get("author_association", "")
    current_run_id = os.getenv("GITHUB_RUN_ID", "")
    if not issue_number or not issue.get("title", "").startswith("[STRIDE-CHAT]"):
        print("Ignoring comment outside the Stride Control Room.")
        return 0
    if association not in ("OWNER", "MEMBER", "COLLABORATOR"):
        comment(issue_number, "Command rejected: only repository owners, members, and collaborators can control Stride.")
        return 0
    if not body.lower().startswith("/stride"):
        print("Ordinary chat message; no command execution requested.")
        return 0

    parts = body.split(maxsplit=2)
    command = parts[1].lower() if len(parts) > 1 else "help"
    argument = parts[2].strip() if len(parts) > 2 else ""
    if command == "help":
        comment(issue_number, "Stride commands: /stride task <instruction>, /stride status, /stride model <Gemini model ID>, /stride pause, /stride resume, /stride stop.")
        return 0
    if command == "status":
        model = get_variable("STRIDE_GEMINI_MODEL") or DEFAULT_MODEL
        runs = request("GET", "/repos/%s/actions/workflows/stride-auto-agent.yml/runs?per_page=10" % REPOSITORY)
        active = [r for r in runs.get("workflow_runs", []) if r.get("status") == "in_progress"]
        if active:
            run = active[0]
            detail = "Agent: running (run #%s, %s)" % (run.get("run_number"), run.get("html_url"))
        else:
            detail = "Agent: idle (no active run detected)"
        comment(issue_number, "Stride Control Room status\n\n%s\nSelected Gemini model: %s\nMain branch: enforced" % (detail, model))
        return 0
    if command == "model":
        if not argument:
            comment(issue_number, "Current Gemini model: %s\nSet one with /stride model gemini-model-id." % (get_variable("STRIDE_GEMINI_MODEL") or DEFAULT_MODEL))
            return 0
        try:
            display_name = validate_model(argument)
            set_variable("STRIDE_GEMINI_MODEL", argument)
            comment(issue_number, "Gemini model updated to %s (%s). New runs use it; an active run adopts it at its next safe checkpoint." % (display_name, argument))
        except Exception as exc:
            comment(issue_number, "Model was not changed: %s" % str(exc)[:900])
        return 0
    if command in ("pause", "resume", "stop"):
        comment(issue_number, "Command recorded: /stride %s. The active worker will apply it at its next safe checkpoint. If no worker is active, it will not start one." % command)
        return 0
    if command == "task":
        if not argument:
            comment(issue_number, "Please provide a task: /stride task <what to implement>")
            return 0
        if active_worker_exists(current_run_id):
            comment(issue_number, "Task received. Another Stride worker is already running; this task will be started after that run finishes. Keep this Control Room open for status updates.")
            return 0
        comment(issue_number, "Task accepted. Starting the real Stride agent on main.\n\nTask: %s" % argument[:2500])
        env = os.environ.copy()
        env["STRIDE_CONTROL_ISSUE"] = str(issue_number)
        env["STRIDE_START_COMMENT_ID"] = str(comment_data.get("id", 0))
        env["STRIDE_TASK_TEXT"] = argument
        env["ISSUE_TITLE"] = "GitHub Control Room task"
        env["ISSUE_BODY"] = argument
        completed = subprocess.run([sys.executable, "scripts/stride_agent.py"], env=env, check=False)
        if completed.returncode == 0:
            comment(issue_number, "Stride agent finished its execution window. Check the commits and validation reports above.")
        else:
            comment(issue_number, "Stride agent exited with code %s. Review the preceding diagnostics before retrying." % completed.returncode)
        return completed.returncode
    comment(issue_number, "Unknown command. Use /stride help to see available commands.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
