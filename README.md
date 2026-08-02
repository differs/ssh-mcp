# ssh-mcp

A Model Context Protocol (MCP) server written in Rust that manages a remote
server over SSH. It runs over stdio and exposes server administration as MCP
tools, so an MCP client (e.g. Crush, Claude, any MCP host) can inspect and
operate the server conversationally.

## Features

- `ssh_run` - run a shell command and get stdout / stderr / exit code
- `ssh_read_file` / `ssh_write_file` - SFTP file read and write (text or base64)
- `ssh_list_dir` - list a remote directory
- `ssh_info` - connection config, auth method, remote OS, active forwards
- `ssh_forward` - local port forwarding (`ssh -L` style), add / list / stop
- `ssh_shell` - persistent interactive bash (state like `cd` survives across calls)
- `ssh_sync` - incremental directory sync over SFTP (size + mtime, up / down)
- `ssh_docker` - docker container management (ps / logs / start / stop / restart)
- `ssh_service` - systemd service management (status / start / stop / restart / enable / disable / daemon-reload)

## Quick start

**1. Set up an ssh-agent and load your keys (do this once per boot)**

```bash
ssh-agent -a ~/.ssh/mcp-agent.sock
SSH_AUTH_SOCK=~/.ssh/mcp-agent.sock ssh-add ~/.ssh/id_rsa   # prompts for passphrase if any
```

To keep the agent alive across terminals and reboots, add this to `~/.bashrc`
(it starts the agent and re-adds the key only when needed):

```bash
if [ -S "$HOME/.ssh/mcp-agent.sock" ] && SSH_AUTH_SOCK="$HOME/.ssh/mcp-agent.sock" ssh-add -l >/dev/null 2>&1; then
    :
else
    [ -S "$HOME/.ssh/mcp-agent.sock" ] || ssh-agent -a "$HOME/.ssh/mcp-agent.sock" >/dev/null 2>&1
    SSH_AUTH_SOCK="$HOME/.ssh/mcp-agent.sock" ssh-add "$HOME/.ssh/id_rsa" 2>/dev/null
fi
```

**2. Configure the MCP server** (Crush `crushrc` example)

One entry per server in `SSH_MCP_HOSTS` (`alias=host:user:key[:port]`,
comma-separated). Leave the key field **empty** for agent-only auth, or set a
key file path to allow a fallback. `SSH_MCP_AGENT_SOCK` points at the agent
from step 1 so a broken system keyring is never used:

```bash
mcp add ssh --type stdio --command /path/to/ssh-mcp \
  --env SSH_MCP_HOSTS 'contab=example.com:root:,vps2=203.0.113.7:root:/home/user/.ssh/vps2_key' \
  --env SSH_MCP_AGENT_SOCK /home/user/.ssh/mcp-agent.sock
```

**3. Restart the MCP client, then use it**

- `ssh_info` lists every host (alias, address, connection state, actual auth method).
- Pass `host: "alias"` to any tool to target a specific server; omit it when only one host is configured.
- Add a server: append `,newalias=host:user:key[:port]` to `SSH_MCP_HOSTS`.
- Remove a server: delete its entry, then restart.

## Configuration

All settings come from environment variables; nothing is hardcoded:

| Variable | Default | Description |
| --- | --- | --- |
| `SSH_MCP_HOSTS` | - | Multi-host list: `name=host:user:key[:port]`, comma-separated |
| `SSH_MCP_HOST` | `127.0.0.1` | Server address (single-host mode, ignored if `SSH_MCP_HOSTS` is set) |
| `SSH_MCP_USER` | `root` | SSH user |
| `SSH_MCP_KEY` | `~/.ssh/id_rsa` | Path to private key file |
| `SSH_MCP_PORT` | `22` | SSH port |
| `SSH_MCP_CONNECT_TIMEOUT` | `15` | Connect timeout (seconds) |
| `SSH_MCP_TIMEOUT` | `120` | Default command timeout (seconds) |
| `SSH_MCP_AGENT` | auto | Use `ssh-agent` before falling back to the key file; set `0` to disable |
| `SSH_MCP_AGENT_SOCK` | - | Explicit ssh-agent socket path; when set, `SSH_AUTH_SOCK` is overridden so agent auth uses this agent |

Authentication prefers `ssh-agent`, so the private key never needs to be
exposed to the MCP server or the conversation. A key file is used as a
fallback when the agent is unavailable. The agent socket is probed with a
short timeout before every connection, so a wedged agent (e.g. a broken
GNOME keyring) degrades to the key file instead of hanging forever.

### Agent-only mode (no key path in config)

Leave the key field empty in `SSH_MCP_HOSTS` and point the server at a
dedicated agent socket. Nothing about the private key (path or contents)
appears in any config file:

```bash
SSH_MCP_HOSTS='contab=example.com:root:' \
SSH_MCP_AGENT_SOCK=/home/user/.ssh/mcp-agent.sock \
  ./target/release/ssh-mcp
```

```bash
# one-time agent setup (or add to ~/.bashrc to keep it alive)
ssh-agent -a ~/.ssh/mcp-agent.sock
SSH_AUTH_SOCK=~/.ssh/mcp-agent.sock ssh-add ~/.ssh/id_rsa
```

## Build

```bash
cargo build --release
# binary: target/release/ssh-mcp
```

Requires a C compiler and CMake (the `libssh2` dependency vendors and builds
libssh2 from source).

## Usage as an MCP server

```bash
SSH_MCP_HOST=example.com SSH_MCP_USER=root SSH_MCP_KEY=~/.ssh/id_rsa \
  ./target/release/ssh-mcp
```

The server speaks MCP over stdio (newline-delimited JSON-RPC, also accepts
`Content-Length` framing). Example client configuration (Crush `crushrc`):

```bash
mcp add ssh --type stdio --command /path/to/ssh-mcp \
  --env SSH_MCP_HOST example.com \
  --env SSH_MCP_USER root \
  --env SSH_MCP_KEY /home/user/.ssh/id_rsa
```

## Managing multiple servers

Set `SSH_MCP_HOSTS` with one entry per server. The `name` is the alias you
pass as the `host` argument to any tool; adding or removing a server is just
editing this list:

```bash
SSH_MCP_HOSTS='contab=109.199.98.112:root:/home/user/.ssh/contab_key,other=203.0.113.7:root:/home/user/.ssh/other_key' \
  ./target/release/ssh-mcp
```

- With a single host, the `host` argument can be omitted.
- With multiple hosts, `host` is required and validated against the names above.
- `ssh_info` lists every configured host with its connection state.
- Each host gets its own lazily-created connection and its own persistent shell.

## Notes

- The SSH host key is not verified (pinned) — suitable for trusted admin
  networks; pinning can be added if needed.
- Persistent shell commands that never return will time out; the shell then
  needs to be closed and restarted.
- Port forwards live only while the MCP server process is running.
