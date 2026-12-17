# Use Nixxa from your editor (ACP)

`nixxa acp` runs Nixxa as an [Agent Client Protocol](https://agentclientprotocol.com) agent. Your editor starts it as a child process and talks to it over stdin and stdout, using newline-delimited JSON-RPC 2.0 (ACP version 1). You type into the editor's agent panel. Nixxa does the work in its sandbox, and the editor shows the messages, tool calls, diffs, plans and approval requests.

## Before you start

1. Install `nixxa` and make sure it's on your `PATH`. Real runs also need `nixxa-sandboxd` next to it, and on Linux, bubblewrap.
2. Open the Nixxa TUI once (`nixxa`) and set up an account with a default model. See [accounts-and-providers.md](accounts-and-providers.md). Without one, the editor session fails with `Configure a default account and model in nixxa first`.
3. Provider keys come from the keychain (accounts you added in the TUI) or from environment variables: `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, `OPENAI_API_KEY`, `MISTRAL_API_KEY`, `GROQ_API_KEY`. `GOOGLE_API_KEY` isn't read. `NIXXA_MODEL` picks the model. Environment keys are read only and never saved.

To check the wiring without a key or network, use `nixxa acp --fake`. It runs a scripted agent with a fake sandbox and keeps nothing in your history.

## Register Nixxa in your editor

Every ACP-capable editor needs the same three things:

| Field | Value |
|---|---|
| Command | `nixxa` (or its absolute path) |
| Arguments | `acp` (add `--fake` for an offline demo) |
| Environment | Optional: a provider key and `NIXXA_MODEL`, if you don't use the keychain |

### Zed

Zed calls these "custom agents" and keeps them under `agent_servers` in your settings file. Open Agent Settings (`agent: open settings`), go to **External Agents**, choose **Add Agent**, then **Add Custom Agent**, and fill in the entry:

```json
{
  "agent_servers": {
    "Nixxa": {
      "type": "custom",
      "command": "nixxa",
      "args": ["acp"],
      "env": {}
    }
  }
}
```

This format comes from [Zed's External Agents documentation](https://zed.dev/docs/ai/external-agents#custom-agents). Nixxa itself hasn't been tested in Zed. Start a thread by picking **Nixxa** in the Agent Panel's new-thread menu.

Here's how to pass a key through the environment instead of the keychain:

```json
"env": {
  "GEMINI_API_KEY": "<your key>",
  "NIXXA_MODEL": "<model id>"
}
```

Your settings file is plain text. If you can, keep keys in the keychain through the TUI.

### Other editors

Not verified against any specific editor. Find where your editor registers an external or custom ACP agent and enter the command, arguments and environment from the table above.

## Pick the account, model and mode

A new session offers two options, and your editor shows them as selectors:

- **Account and model**: each account you set up, together with its saved model. The account pinned to this directory comes first, then your default.
- **Mode**: Ask, Plan, Auto or Locked. New sessions start in Ask. See [modes-and-approvals.md](modes-and-approvals.md) for what each mode allows.

You can change mode during a turn. Switching to Locked blocks subsequent writes and commands, including the next step of an approved plan, and refuses a permission request still open in the editor (answering it afterwards changes nothing). It doesn't undo work or stop an action already running. Change the account or model between prompts only.

## Approvals

When Nixxa needs your consent, the editor shows a permission request with two choices, **Allow once** and **Reject**. The request includes the action, why it needs approval, and the raw input (the command, path or content).

- Only an explicit Allow once lets the action run. Rejecting, closing the request or cancelling the turn denies it.
- In Auto mode, actions that only ask because of the mode run without a prompt. Actions your project policy always asks about still prompt.
- A plan asks once, as "Approve entire plan: ...". Approving it covers every step in the plan.

## Diffs and plans

- A file write shows up as a diff with the new contents.
- A patch shows each changed fragment as a diff, followed by the unified diff from the sandbox.
- A plan shows up as a plan list. Steps move from pending to in progress to completed as Nixxa works. If the plan is rejected or stops, the list is cleared and the plan's tool call is marked failed.

## The editor never writes

All writes happen inside Nixxa's sandbox, which mounts the session's working directory. The editor doesn't apply edits. It just sees files change on disk the way it would for any outside change. If the sandbox can't start, the session fails. Nixxa never falls back to running on your machine directly.

Your project policy, protected paths, budgets and secret scrubbing all apply, just like in the TUI. The editor receives each complete reply after secret scrubbing, not individual tokens as the model generates them. Sessions go into your normal Nixxa history. See [policy-and-budgets.md](policy-and-budgets.md) and [audit-and-replay.md](audit-and-replay.md).

## Cancel

Use your editor's stop or cancel button. Nixxa interrupts the turn, treats any open permission request as rejected, sends its final updates, and ends the prompt with the stop reason `cancelled`. A normal finish reports `end_turn`.

## Limits

- **Unsaved buffers aren't read.** Nixxa only sees what's on disk. Save first.
- Prompts can contain text and resource links (file references). Resource links reach Nixxa as their URI text. Images and other content types are refused.
- Your editor's MCP servers aren't supported (see below).
- Personal knowledge sources aren't available here, past sessions can't be loaded into the editor, and Nixxa doesn't start turns on its own. Every turn begins with your prompt.
- The working directory has to be an absolute path to an existing directory.

## Troubleshooting

| Symptom | Cause and fix |
|---|---|
| `Configure a default account and model in nixxa first` | Open `nixxa`, add an account and set a default model. |
| `Editor MCP servers are not supported` | The editor sent MCP servers with the new session. Nixxa only accepts an empty list. Zed can forward its MCP servers to external agents, so remove them or turn them off for this agent if your editor allows it. |
| `cwd must be an absolute directory` | Open a folder or project before you start the thread. |
| `Sandbox startup timed out`, or a sandbox or workspace error | Check that `nixxa-sandboxd` sits next to `nixxa` and that bubblewrap works (Linux). Nixxa won't run outside the sandbox. |
| `Turn already in progress` | Wait for the turn to end, or cancel it, before sending another prompt or changing the account or model. You can still change mode. |
| `Model changed; reopen session` | The account's saved model changed after the session opened. Start a new thread. |
| `Expected text or resource links` | The prompt was empty or only had unsupported content, such as an image. |
| Nothing happens at all | Run `nixxa acp --fake` from the editor to check the command and path. In Zed, `dev: open acp logs` shows the raw messages. |
