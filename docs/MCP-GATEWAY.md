# Central MCP servers

Settings → MCP servers configures upstream servers once on the main Agentworks
host. Choose the projects that may use each server. Every session in those
projects receives its tools through the Agentworks MCP connection it already
uses, including sessions on remote workers. Ungrouped sessions and external
controllers do not receive upstream tools. Existing Agentworks communication
permissions do not grant or deny access to these project-assigned tools.

HTTP connections use Streamable HTTP. Command connections use stdio and require
an absolute executable path. Commands run on the main service host, in the optional
configured working directory (the service's directory by default). They do not
run in a remote session's checkout. Each session gets separate upstream connections
and child processes. Connections open lazily when tools are listed or called.

For command arguments, enter one argument per line. No shell expands or evaluates
them. Credential mappings reference the **main service's environment**, without
storing credential values in the catalog:

- HTTP: `Authorization=DOCS_AUTHORIZATION`, where the service environment contains
  `DOCS_AUTHORIZATION=Bearer …`.
- Command: `API_TOKEN=DOCS_TOKEN`, where the service environment contains `DOCS_TOKEN`.

Command servers inherit a small set of host variables (PATH, HOME, USER, temporary
folders and Windows application directories), plus their explicit mappings.
Agentworks internal environment variables cannot be mapped. Gateway-owned
credential values are registered with session redaction and scrubbed from tool
results. HTTP redirects are disabled to prevent credential forwarding to another
host. Changing service environment credentials requires restarting the service.

Each call checks project assignment and its regex permission policy. With no
matching rule, it prompts through the existing permission UI:

- **Allow once** forwards only that saved tool call and its arguments.
- **Allow this tool for this session** allows later calls to that tool, including
  different arguments. Other tools and sessions still ask. The approval includes
  the server configuration and tool definition, so changed definitions ask again.
- **Deny**, cancellation, or an unanswered permission request does not forward it.

## Regex permissions and route preview

Choose **Tools & permissions** on a server card to discover its tools and inspect
their permissions. Discovery connects to the server (and launches a configured
stdio command) without calling any tools. The table lists canonical routes such
as `documentation/read_document`, their permission, and the rule that applies.
Gateway-generated tool names are not used for regex matching.

Each server has an ordered list of regex rules with **Prompt**, **Always allow**,
or **Deny**. The first matching rule wins. Unmatched routes always default to
Prompt. Reorder specific exceptions above broader rules. For example:

| Regex | Permission |
| --- | --- |
| `^documentation/delete_` | Deny |
| `^documentation/(read_|search_)` | Always allow |
| All remaining routes | Prompt (default) |

**Add exact rule** inserts an escaped, anchored regex for the selected route at
the top of the list, initially set to Prompt. You can also type broader regexes.
Matching is case-sensitive unless the regex specifies a flag such as `(?i)`;
use `^` and `$` for exact boundaries. Patterns use Rust's `regex` syntax, without
lookaround or backreferences. Invalid or overly complex patterns cannot be saved.
There are at most 64 rules per server, with patterns of 1–512 bytes.

Always allow skips the Agentworks permission card for every matching call,
including new matching tools and any arguments. Deny prevents forwarding and
cannot be bypassed by remembered session approval. Prompt retains the existing
once/session/deny approval choices. Project assignment is still required.

Preview uses the **current unsaved rules** and the same Rust policy evaluator as
actual calls. Editing rules reevaluates the discovered route names without
reconnecting. Changing connection fields requires discovering the tools again.
The preview shows configured permissions; it does not include a particular
session's remembered approvals. Disabled servers remain unavailable to sessions.
Saving any rule change invalidates previous session approvals and pending calls.

Rules are stored with each server as `permissionRules`:

```json
{
  "permissionRules": [
    {"pattern": "^documentation/delete_", "permission": "deny"},
    {"pattern": "^documentation/(read_|search_)", "permission": "allow"}
  ]
}
```

`POST /api/mcp/preview` accepts `{ "server": <server-config> }` to discover tools.
Adding `"toolNames": ["read_document", "delete_document"]` reevaluates names
without opening an upstream connection. It returns route names and decisions
containing `permission` and a zero-based `ruleIndex` (null for the default).
Previewing a draft does not save it or change any session's permissions.

Permission requests wait up to ten minutes; forwarded calls have a five-minute
limit. Configuration changes revoke outstanding calls and remembered approvals,
and refresh harnesses when idle (after the active turn when busy). A resumed
harness also clears remembered upstream approvals. Revocation/cancellation after
forwarding cannot undo a mutation already performed by an upstream server.
The gateway does not automatically replay failed or uncertain calls.

This first version proxies **tools** and preserves MCP content blocks, structured
content, and tool error flags. It does not expose upstream resources, prompts,
sampling, interactive elicitation, long-running MCP tasks, or an OAuth login UI.
Authentication uses the configured service environment variables. Upstream
connection/discovery failures are surfaced, rather than silently dropping tools.
Tool names are namespaced and bounded to prevent collisions across servers.

Configuration is stored in the existing catalog and can also be managed with
`GET /api/mcp/servers` and `PUT /api/mcp/servers`:

```json
{
  "servers": [{
    "name": "docs",
    "enabled": true,
    "projectIds": ["<project-id>"],
    "type": "http",
    "url": "https://example.com/mcp",
    "headersFromEnv": {"Authorization": "DOCS_AUTHORIZATION"}
  }]
}
```

For command servers, replace `type`, `url`, and `headersFromEnv` with:

```json
{
  "type": "stdio",
  "command": "/absolute/path/to/server",
  "args": ["--stdio"],
  "cwd": "/absolute/path/to/workspace",
  "envFromEnv": {"API_TOKEN": "DOCS_TOKEN"}
}
```

The gateway currently supports up to eight configured servers, 256 tools per
server, 32 outstanding/recent calls per session, and 1 MiB tool results.

## Session-launched servers (local host)

Some stdio servers must run as the session itself: in its working directory,
with its full environment. They also may run longer than the gateway allows. Listed
under `sessionMcpServers` in the settings, they skip the gateway. Each local
session's harness launches its own process next to the Agentworks bridge, with no
Agentworks approval step. The harness's own tool permissions apply. Sessions on
remote hosts never get them. A change applies when a harness next starts.

There is no form for them yet. `PUT /api/settings` replaces the other settings
too, so read them first and send them back with the list:

```sh
curl -s http://<service>/api/settings \
  | jq '.sessionMcpServers = [{"name":"bazel","command":"/home/me/.cargo/bin/bazel-mcp","args":[]}]' \
  | curl -X PUT http://<service>/api/settings -H 'content-type: application/json' -d @-
```

Omitting `sessionMcpServers` keeps the saved list, and `[]` clears it. Names use
letters, digits, `-` and `_`, and `agentworks` is reserved. Commands are absolute
paths. Every server starts through `agentworks mcp-launch <session dir> <command>
[args...]`, which enters the session directory and then becomes the server.
Antigravity otherwise starts servers in its own directory. Codex passes only a few
variables to its MCP servers, so `codex-acp` forwards every inherited name through
`env_vars`. The demo harness records servers but never starts them.

Verification: after building, run `npm run test:mcp-upstreams`. To use a Bazel
binary, set `AGENTWORKS_BINARY=.bazel/bin/crates/agentworks/agentworks`.
