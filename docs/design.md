# Design

Lejce runs coding agents for other programs. Two programs use it:

- **Kuterlapa** controls a Mac by voice and a game controller. It asks a
  model short questions and shows the model's work in an overlay.
- **Lemat** is a math board. It holds a long conversation with one agent
  and shows proofs step by step.

Both need the same things: start an engine, send it messages, read what it
does, answer its questions, and count tokens. Kuterlapa had this code
(`core/src/engines.rs`, `activity.rs`, part of `approvals.rs`). Lejce took
it over, so that both programs share one copy.

## Engines

| Engine      | Command                                                                          | Protocol                         |
| ----------- | -------------------------------------------------------------------------------- | -------------------------------- |
| Claude Code | `claude -p --input-format stream-json --output-format stream-json --verbose`     | JSON lines in, JSON lines out    |
| pi          | `pi --mode rpc`                                                                  | JSON-RPC style lines             |
| Codex       | `codex app-server`                                                               | JSON-RPC, both ways              |

Every engine reports the same events to the program:

- text and thinking, as they stream;
- a tool call, and later its result;
- a question for the user (a permission prompt, or a choice);
- token usage: input, cache read, cache write, output, cost;
- the end of a turn, or an error.

Codex runs as its app server, not `codex exec --json`: the app server keeps
a thread across turns, streams the same items, and asks for approvals with
requests of its own. `codex exec` would start a process per message.

## Hosts

An engine runs on this machine or on another machine over SSH, in a given
folder (`Host` in `src/host.rs`). The engine then reads that machine's
files and its own settings there (`CLAUDE.md`, memory, hooks).

Over SSH the engine runs detached from the connection (`src/detached.rs`),
because a laptop that moves to another network drops its connections. An
engine whose pipes ran through ssh then lost the message it was sent, or
its answer, and nobody could tell which. Now:

- One ssh starts the engine in `~/.cache/lejce/runs/<id>` on the remote
  machine, in a process group of its own. Its input is the file `in`,
  which `tail -f` feeds to it through a fifo, so its input never ends.
  Its output goes to the file `out`.
- A second ssh, the connection, sends `out` from a byte offset and appends
  each line it gets to `in`, confirming it with the new size of `in`.
- When the connection drops, the engine goes on. Lejce connects again,
  with waits of 1, 3, 5, 10, 20 and then 30 seconds, until it works or
  the program cancels. `Activity::reconnecting` says which attempt it is.
  The new connection reads `out` from where the old one stopped, and
  Lejce sends again whatever `in` does not have yet. Nothing is lost, and
  nothing goes twice. It works the same for every engine, because every
  engine talks in lines of JSON.
- A dropped connection may still hold a forwarded port on the remote side.
  Lejce then frees it (`ss` or `lsof`) and connects again.
- ssh runs with `ServerAliveInterval=10`, so a dead connection ends within
  about half a minute.
- Closing the conversation stops the engine and removes its folder. An
  engine nobody talks to for two hours stops by itself, and a folder older
  than a day goes when the next engine starts. A cancel while there is no
  connection cannot reach the engine, so the idle stop ends it later.

## Conversations

- One engine process serves one conversation and stays alive between
  messages, so the program does not pay the start-up time for each message.
- The program owns the conversation history, in its own format. The
  engine's own session files only help to resume: when they are gone, or
  when the user switches the engine, the program sends the history again.
- Lejce names the engine session explicitly (`--session-id`, `--resume`).
  It never uses `--continue`: that takes the latest conversation in the
  folder, which may belong to another program or to a terminal session.
- When the engine no longer has the session, the message ends with
  `Error::SessionGone`, and the program sends the history in a new one.
  Claude Code reports a missing session; pi creates it empty, so Lejce
  first asks pi how many messages the session has (`get_state`).
- `run()` is one message on a new conversation without a session. Kuterlapa
  uses it.
- One message gets one answer. Claude Code may send a subagent or a long
  shell command to the background. Then its first `result` says that the
  work still runs, and the real answer comes in a later `result`, after
  the message has ended. Lejce therefore starts Claude Code with
  `CLAUDE_CODE_DISABLE_BACKGROUND_TASKS=1`.
- `Conversation::compact` asks the engine to compact its context now:
  Claude Code gets `/compact`, pi its `compact` command. Claude Code
  reports it with a `compact_boundary` event and ends with an empty
  `result` with no turn. `Activity::compacted` holds the tokens before
  and after. Codex cannot do it here.
- A subagent's tool calls come as whole messages marked with
  `parent_tool_use_id`. `Activity` keeps them as steps under the step that
  started the subagent, and `to_json` puts them in that step's `steps`.

## MCP servers

The program gives a list of MCP servers. Each engine takes them its own way:

- Claude Code: `--mcp-config` (stdio or HTTP servers);
- Codex: `-c mcp_servers.<name>...`;
- pi: an extension (`src/pi-mcp.ts`) reads the servers from an
  environment variable and registers them with pi's own MCP support.

The engine's own MCP servers, from its settings on its machine, come too
when `Tools::own_servers` is true. Then the engine sees what it sees in a
terminal. False keeps only the program's servers: Claude Code gets
`--strict-mcp-config`. pi and Codex always load their own servers. pi
cannot drop them, because its MCP support also carries the program's
servers.

`Tools::builtin` names the engine's own tools to keep. None keeps all of
them, again as in a terminal. An empty list keeps none, and Codex then
keeps its shell, but only to read.

A server on this machine and an engine on another machine meet through SSH.
The program marks such an HTTP server `forward`. Lejce picks a random port
from 20000 to 59999 on the remote machine, adds `ssh -R <port>:<host>:<port>`
with `ExitOnForwardFailure`, and points the engine's configuration at
`127.0.0.1:<port>`. A taken port stops ssh, so the engine never starts
without its tools. A stdio server runs where the engine runs, so over SSH
its command must exist on the remote machine.

Over SSH, pi's extensions go to `~/.cache/lejce/` on the remote machine,
and the server list goes through `env` on the remote command line.

The forwarded port is open only on the remote machine's loopback
interface, unless that machine's sshd has `GatewayPorts yes`: then it
listens on every address, and other machines can reach the local server.
Lejce cannot change this from the client. Such a server must use
`GatewayPorts clientspecified` (or `no`). A program should also protect
its tools itself, for example with a secret token in the URL, because
other users of the remote machine can reach the port too.

## Hooks

The user's own Claude Code hooks run for every session in a folder. A
program can turn them off for its engine (`Setup::disable_hooks`, which
passes `--settings {"disableAllHooks":true}`), so that hooks meant for the
user's terminal sessions do not catch the program's sessions. pi has no
such setting in Lejce: its extensions guard the tools, so they stay.

## Questions from the engine

- Claude Code: with `--permission-prompt-tool stdio`, each permission prompt
  comes as a control request (`can_use_tool`) on the engine's output, and
  the answer goes back on its input. The plan was an MCP tool; the control
  requests travel in the engine's own pipe instead, so they work over SSH
  with no server and no forwarded port.
- pi: `extension_ui_request` (select, confirm) from extensions such as a
  permission guard.
- Codex: its approval requests (`item/commandExecution/requestApproval`,
  `item/fileChange/requestApproval`).

The program shows the question and returns the answer through Lejce.

`Tools::permissions` says who decides a tool call that the engine's own
rules do not settle. `Permissions::Auto` lets the engine's classifier
decide: Claude Code's `auto` mode, Codex's auto reviewer, and for pi its
own extensions (a permission classifier, if the user has one).
`Permissions::Ask` asks the user: Claude Code's `default` mode with the
prompts above, Codex's `untrusted` policy. The user's own allow rules still
apply, so a call they already allow does not ask. pi has no such mode, so
Lejce gives it an extension (`src/pi-ask.ts`) that asks before every tool
call. pi's other extensions still judge each call, so a classifier that is
unsure may ask too.

## Cancelling

Each engine runs in its own process group. Cancelling stops the whole group,
so that tools the engine started stop too.

Over SSH, the local process is ssh, and ending it leaves the remote engine
running. The remote shell therefore writes `lejce-pid <pid>` to the error
output before it starts the engine, and the engine leads its own process
group there. Cancelling, or dropping a conversation that still runs, sends
the signals to that group over a new ssh connection.

## Steps

1. Done: move the code from Kuterlapa: process start and cancel, the
   stream parsers, usage, the pi dialogs. Kuterlapa depends on Lejce.
2. Done: long-lived conversations and explicit session ids (Lemat needs
   them; Kuterlapa sends one message per process).
3. Done: SSH hosts with forwarded MCP servers.
4. Done: permission prompts for Claude Code (through its control
   requests, not an MCP tool).
5. Done: Codex, through its app server.

Not done yet: Codex threads cannot be named before they start, so
`Conversation::session()` gives Codex's own id. Codex keeps the user's MCP
servers from `~/.codex/config.toml` next to the program's, and Lejce cannot
turn off Codex's hooks.
