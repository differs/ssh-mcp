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

## Configuration

All settings come from environment variables; nothing is hardcoded:

| Variable | Default | Description |
| --- | --- | --- |
| `SSH_MCP_HOST` | `127.0.0.1` | Server address |
| `SSH_MCP_USER` | `root` | SSH user |
| `SSH_MCP_KEY` | `~/.ssh/id_rsa` | Path to private key file |
| `SSH_MCP_PORT` | `22` | SSH port |
| `SSH_MCP_CONNECT_TIMEOUT` | `15` | Connect timeout (seconds) |
| `SSH_MCP_TIMEOUT` | `120` | Default command timeout (seconds) |
| `SSH_MCP_AGENT` | auto | Use `ssh-agent` (`SSH_AUTH_SOCK`) before falling back to the key file; set `0` to disable |

Authentication prefers `ssh-agent`, so the private key never needs to be
exposed to the MCP server or the conversation. A key file is used as a
fallback when the agent is unavailable.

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

## Notes

- The SSH host key is not verified (pinned) — suitable for trusted admin
  networks; pinning can be added if needed.
- Persistent shell commands that never return will time out; the shell then
  needs to be closed and restarted.
- Port forwards live only while the MCP server process is running.
