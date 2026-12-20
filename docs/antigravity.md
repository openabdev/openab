# Google Antigravity CLI (agy)

OpenAB supports [Google Antigravity CLI](https://antigravity.google/) via Google's [native `agy acp` server](https://antigravity.google/docs/cli/acp). Native ACP accepts Discord image prompts, exposes base models through `/models` and reasoning effort through `/effort` (`thought_level` when supported by the active model), and can resume sessions created with native ACP. However, a resumed native-ACP session may restore the conversation without preserving the previously selected `model`, `thought_level`, or `mode` (observed on `agy 1.6.0`; tracked upstream in [`google-antigravity/antigravity-cli#1460`](https://github.com/google-antigravity/antigravity-cli/issues/1460)).

> **Note:** The legacy `agy-acp` shim has been deprecated and removed now that `antigravity-cli` natively supports `agy acp`.

## Recovering a legacy thread

If an existing Discord thread was created with the legacy `agy-acp` adapter, native `agy acp` may accept `session/load` with the legacy session ID and return `trajectory not found` when you send a message. Run [`/reset`](slash-commands.md#reset) in the affected Discord thread to clear the previous session and start a fresh native ACP session, or start a new Discord thread.

## Docker

```bash
docker build -f Dockerfile.antigravity -t openab-antigravity .
```

## Authentication

Antigravity CLI uses Google Sign-In (OAuth). Run `agy acp --login` (or `$OPENAB_AGENT_AUTH_COMMAND`) inside the container:

```bash
kubectl exec -it deployment/openab-antigravity -- sh -c 'exec $OPENAB_AGENT_AUTH_COMMAND'
```

Complete the device flow in your browser. Persist the agent's home directory to retain your sign-in across container replacements.

## Helm

This example deploys only Antigravity and uses the image's default `agy acp` command. Replace the bot token and channel ID before deploying.

```yaml
agents:
  kiro:
    enabled: false
  antigravity:
    image: ghcr.io/openabdev/openab:pre-beta-antigravity
    discord:
      botToken: "YOUR_DISCORD_BOT_TOKEN"
    configToml: |
      [discord]
      bot_token = "${DISCORD_BOT_TOKEN}"
      allowed_channels = ["123456789"]
```
