import os
import sys
import json
import time
import subprocess
import http.client

API_KEY = os.getenv("GEMINI_API_KEY")
STATUS_WEBHOOK = os.getenv("DISCORD_STATUS_WEBHOOK")
CHAT_WEBHOOK = os.getenv("DISCORD_CHAT_WEBHOOK")

if not all([API_KEY, STATUS_WEBHOOK, CHAT_WEBHOOK]):
    print("Critical Infrastructure Configuration Deficit Detected!")
    sys.exit(1)

def send_discord_log(webhook_url, content_text):
    try:
        url_segments = webhook_url.replace("https://discord.com", "").split("/")
        w_id, w_token = url_segments[0], url_segments[1]
        
        connection = http.client.HTTPSConnection("discord.com")
        payload = json.dumps({"content": content_text})
        headers = {'Content-Type': 'application/json'}
        connection.request("POST", f"/api/webhooks/{w_id}/{w_token}", payload, headers)
        connection.getresponse().read() # Fix: Removed variable stacking assignment
    except Exception as e:
        print(f"Metrics submission fallback logging failure: {str(e)}")

def query_gemini_engine(orchestration_prompt):
    conn = http.client.HTTPSConnection("googleapis.com") # Fix: Accurate host url
    payload = json.dumps({
        "contents": [{"parts": [{"text": orchestration_prompt}]}],
        "generationConfig": {"temperature": 0.25, "responseMimeType": "application/json"}
    })
    headers = {'Content-Type': 'application/json'}
    url = f"/v1beta/models/gemini-2.5-flash:generateContent?key={API_KEY}"
    
    conn.request("POST", url, payload, headers)
    response_chunk = conn.getresponse().read().decode("utf-8") # Fix: Replaced syntax string corruption
    try:
        return json.loads(response_chunk)['candidates'][0]['content']['parts'][0]['text']
    except Exception:
        raise Exception(f"Upstream JSON validation failure: {response_chunk}")

def run_project_compilation_checks():
    rust_diagnostics = subprocess.run(["cargo", "check", "--manifest-path", "runtime-rust/Cargo.toml"], capture_output=True, text=True)
    if rust_diagnostics.returncode != 0:
        return False, rust_diagnostics.stderr
    return True, "Workspace status clean."

def main():
    start_time = time.time()
    MAX_TIME_BUDGET = 5.6 * 60 * 60 
    
    initial_intent = os.getenv("ISSUE_TITLE", "Automated Architecture Expansion Sequence Initiated")
    initial_details = os.getenv("ISSUE_BODY", "Standard autonomous optimization loop pipeline execution active.")
    
    send_discord_log(STATUS_WEBHOOK, f"🏁 **Stride Grand Strategy Pipeline Fully Active.**\n*Objective State:* {initial_intent}\nSystem operating with 6-Hour continuous processing capacity window.")
    
    override_instruction = f"Initial Trigger Intent: {initial_intent}\nDetails: {initial_details}"
    
    while (time.time() - start_time) < MAX_TIME_BUDGET:
        current_elapsed_m = int((time.time() - start_time) / 60)
        
        workspace_context = ""
        if os.path.exists("STRIDE_HANDOFF.md"):
            with open("STRIDE_HANDOFF.md", "r") as f:
                workspace_context = f"\n--- Critical Project Architecture Baseline Documents ---\n{f.read()}"
        
        global_intent_prompt = f"""
        You are an autonomous Lead Systems Architect managing Stride.
        Your core mandate is optimizing Stride to achieve ultimate Android App compatibility targets.
        You are running on a 6-hour continuous computing block. Choose a practical 30-45 minute milestone code optimization chunk.
        
        Current Workspace State Context: {workspace_context}
        Latest External Operational Override Target: {override_instruction}
        
        RULE: If 'Latest External Operational Override Target' is empty or completed, evaluate the codebase and determine the NEXT most critical, useful architectural step to build out application support (e.g., FFI bridges, DEX decoding structures, or environment hooks). Do NOT stop, wait, or pause.
        
        Output valid code implementation maps.
        Respond ONLY with a JSON dictionary block:
        {{"discord_status": "Short concise logging update for the team...", "filepath": "target/path/to/file.rs", "code": "raw source contents here"}}
        """
        
        try:
            raw_ai_payload = query_gemini_engine(global_intent_prompt)
            execution_patch = json.loads(raw_ai_payload)
            
            send_discord_log(STATUS_WEBHOOK, f"🧱 **Processing Architectural Block:** {execution_patch['discord_status']}")
            
            target_path = execution_patch["filepath"]
            os.makedirs(os.path.dirname(target_path), exist_ok=True)
            with open(target_path, "w") as f:
                f.write(execution_patch["code"])
                
            compiles_cleanly, logging_diagnostics = run_project_compilation_checks()
            if compiles_cleanly:
                send_discord_log(STATUS_WEBHOOK, f"⚙️ **Compilation Pass:** Milestone chunk integrated successfully.")
                subprocess.run(["git", "config", "user.name", "Stride Cloud Engineer"])
                subprocess.run(["git", "config", "user.email", "engineer@stride.internal"])
                subprocess.run(["git", "add", "."])
                subprocess.run(["git", "commit", "-m", f"auto-patch: {execution_patch['discord_status']}"])
                subprocess.run(["git", "push"])
                
                override_instruction = ""
            else:
                send_discord_log(STATUS_WEBHOOK, f"⚠️ **Compilation Validation Exception Encountered:** Compiler engine threw errors. Activating dynamic self-repair sequences...")
                override_instruction = f"CURRENT IMPERATIVE TASK: Fix the structural compilation error you just created in the last step. Diagnostics:\n{logging_diagnostics}"
                continue
                
        except Exception as pipeline_error:
            send_discord_log(STATUS_WEBHOOK, f"🚨 **Core Worker Loop Pipeline Delay Exception:** {str(pipeline_error)}")
            time.sleep(30)
            
        time.sleep(45)
        
    send_discord_log(STATUS_WEBHOOK, f"🏁 **6-Hour Cloud Compute Window Successfully Completed.** System context clean down routine running.")

if __name__ == "__main__":
    main()
