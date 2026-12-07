# Stride Discord control bridge

This Cloudflare Worker is the incoming Discord interaction receiver. The existing Discord status webhook is outgoing-only and cannot receive chat commands.

Commands:
- /stride task instruction:<task> — dispatch a real task to GitHub Actions on main.
- /stride status — show worker state and selected model.
- /stride model — show the current Gemini model.
- /stride model name:<model> — change model for active and future worker checkpoints.
- /stride pause, /stride resume, /stride stop — control the worker at safe checkpoints.

The bridge verifies Discord Ed25519 signatures, optionally restricts allowed Discord user IDs, stores controls in Cloudflare KV, and dispatches tasks using GitHub repository_dispatch. The GitHub token never reaches Discord.

Deployment:
1. Create a Cloudflare Worker named stride-discord-bridge.
2. Create a KV namespace and replace the placeholder id in wrangler.toml.
3. Deploy this directory with Wrangler.
4. Add Worker secrets: DISCORD_PUBLIC_KEY, DISCORD_APPLICATION_ID, DISCORD_BOT_TOKEN, GITHUB_TOKEN, STRIDE_BRIDGE_SECRET, BRIDGE_ADMIN_SECRET, ALLOWED_DISCORD_USER_IDS. Optionally set DISCORD_GUILD_ID for immediate guild command registration.
5. Set the Discord application's Interactions Endpoint URL to https://<worker-domain>/discord/interactions.
6. POST to https://<worker-domain>/register with Authorization: Bearer <BRIDGE_ADMIN_SECRET>.
7. Add GitHub repository secrets STRIDE_BRIDGE_URL (Worker origin) and STRIDE_BRIDGE_SECRET (same shared secret). Keep GEMINI_API_KEY and DISCORD_STATUS_WEBHOOK.

GitHub token must be fine-grained, limited to this repository, with Contents read/write permission for repository_dispatch. Never commit secrets or .dev.vars.
