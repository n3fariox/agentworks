# Octobot event streams

Optional. An [octobot](https://github.com/tanium/octobot) server that enables its `[events]` gRPC stream sends each user a thin hint (repository, event kind, action, PR or issue number) whenever it notifies them about a pull request, review, comment or push. Agentworks fetches just that pull request when a hint arrives, and polls much less often while hints are flowing.

Configure servers in **Settings → GitHub → Octobot event streams**. Enter the address and GitHub account, then choose **Add octobot server**. Its card below shows **Store key…**, an editable ssh-agent path and the polling interval. Each server has:

- **Address**, such as `https://octobot.example.com`. Plain `http://` is accepted for local testing.
- **GitHub account**: one of the configured GitHub connections. Octobot is asked for that login's hints, and they are applied to repositories on that connection's host. The stream runs only while both the server entry and the GitHub connection are enabled.
- **ssh-agent socket or directory** (optional). Octobot checks identity by having the client sign a challenge with an SSH key registered to the GitHub account. Agentworks signs through an ssh-agent on the main host. No GitHub token is sent to octobot. When the field is empty, it uses the service's `SSH_AUTH_SOCK`, or else every agent in `~/.ssh/agent` (see below), or on Windows the OpenSSH Authentication Agent service (`\\.\pipe\openssh-ssh-agent`). The field suggests agents found on the server.
- **SSH key** (optional): a key stored with your secrets, used before any agent. See below.
- **Poll every (minutes) while connected**: the reconciliation interval, 5–240 minutes, 30 by default.

Several servers can be configured, for example one per GitHub Enterprise instance.

## Signing: a stored key or an ssh-agent

A stream signs with the server's stored key when it has one, and otherwise, or when that key cannot be read, through an ssh-agent.

**Stored key.** **Store key…** takes an OpenSSH private key, pasted or loaded from a file in the browser. A passphrase-protected key is decrypted once with its passphrase, which is not kept; the decrypted key is stored as a [service credential](SECRETS.md#service-credentials), encrypted with your secrets. Unlocking secrets then protects it in place of the passphrase, and no session can list, be assigned or use it. Only its fingerprint is in the settings. It works the same on every platform and needs no agent.

The first connect after Agentworks starts reads the key, so secrets must be unlocked then. Octobot then holds it until Agentworks stops, the server is removed or its key replaced, or you choose **Lock now** in Settings → Secrets; the idle lock does not drop it, so reconnects work unattended overnight. It is held as OpenSSH text in memory of its own: on Linux excluded from core dumps and, where the memory-lock limit allows, from swap; everywhere zeroed when dropped. A usable private key exists only while a challenge is signed. While secrets are locked and the key is not held, the server's status says so and an unlock reconnects it at once; an agent with a registered key still signs meanwhile. Removing the server or its key deletes the stored credential.

**ssh-agent.** A key with a passphrase works once it is added to the agent (`ssh-add`). The agent keeps the unlocked key; Agentworks never sees the passphrase.

A stream signs once, when it connects. An open stream needs nothing more from the agent; octobot itself rechecks every 5 minutes that the account and key are still registered. Every reconnect (octobot restarting, a network drop, Agentworks restarting) signs again, so an agent must hold the key at that moment.

**Agent directories.** OpenSSH 10.1 and later put agent sockets in `~/.ssh/agent`: one per `ssh-agent`, and one per SSH login with a forwarded agent. Each is randomly named and disappears when its agent or session ends, so a socket path saved in settings would soon be stale. Give the directory instead, or leave the field empty when the service has no `SSH_AUTH_SOCK`: at each connect Agentworks scans the directory, skips sockets whose session has ended, and signs through the newest agent that holds a key registered on GitHub.

With only forwarded agents, a reconnect while no session is open fails until you next log in. The status says so, and polling continues at the normal interval meanwhile. For streams that recover on their own, keep a long-lived agent: `ssh-agent` started once (for example systemd's user `ssh-agent.socket`), with the key added without a lifetime (no `ssh-add -t`). After a reboot, add the key again and choose **Reconnect now**; otherwise the stream retries within a minute. A hardware key asks for a touch only at connect.

## What a hint does

A hint is a cue, not data. Hints are coalesced per PR: the first starts a 3-second window, and later hints for the same PR in that window share its fetch. The window is not extended, so a busy PR still refreshes within it, and a hint arriving after the fetch starts a new window. Fetches run beside the stream, one at a time, so a slow GitHub never stalls the stream (octobot drops streams that fall behind). At most 1024 PRs wait at once; beyond that, hints are dropped and polling covers them.

For each coalesced PR, Agentworks makes one GraphQL request for that PR with the main host's credentials: its status, reviews, checks, assignees, review requests and the account's own pending review. The result is patched into every cache that shows the PR:

| Cache | Effect |
| --- | --- |
| Shared PR status pool | Session panels, badges and the PR browser show the new status |
| Session branch snapshots | A PR opened from a tracked branch is added |
| Review-request membership (automations) | Assigned/requested flags are set or cleared for each watching account |
| PR browser listing | The row is added, updated or removed; the pending-review reminder updates |

Only sessions that already show the PR, or track its head branch, are woken. They refresh from the patched caches without another GitHub request, so hooks and badges see `pr.status_changed` within seconds.

A team review request cannot be resolved from one PR, because whether the account belongs to that team takes a search. Only then is that one membership entry (or the account's PR browser listing) dropped, so the next read searches again.

Hints without a PR (pushes or commit comments outside one) and hints for issues are ignored; polling covers them. A hinted PR that cannot be fetched is reported on the server's status line. Only a GitHub rate limit pauses the account's other reads.

## Polling while connected

While a stream for an account is connected, that account's session tracking, review-request automations and PR browser poll at the reconciliation interval instead of the host's polling interval (whichever is longer). Exceptions:

- **CI still running.** Octobot sends no check events, so a snapshot or listing with an open PR whose checks are pending keeps the normal interval until they settle.
- **Failures.** Retry backoff stays on the normal interval.
- **Disconnects.** When a stream drops or its server is disabled, sessions scheduled at the slow interval are pulled back to poll within the normal one, and cache lifetimes return to normal at once. Reconnecting does not force a refresh: polling continued while disconnected.

Octobot only hints at changes it notifies the account about, such as PRs it authored, is reviewing or is mentioned in. A session tracking someone else's PR may learn of changes only at the reconciliation interval; lower it if that matters.

The open PR browser rereads its listing every 15 seconds while live. That is a local read; it reaches GitHub only when the listing is due.

## Status

Each server shows its live state: connecting, connected (with hint count and the time of the last one), or disconnected with the error and next retry time. Errors that need action are marked as needing attention and say what to do: an unreachable agent, an agent with no keys loaded, or loaded keys none of which is registered on GitHub for the account. The client reconnects on its own with backoff of up to a minute; **Reconnect now** restarts the stream at once.

The **GitHub** tab shows a warning banner, like the unsubmitted-review one, for each enabled server whose hints are not arriving. It says why, that updates have fallen back to the normal polling interval, and offers **Reconnect now** and **Settings**. A stream that drops usually reconnects within seconds, so the banner waits until it has been down for a minute. A problem only you can fix (the agent, the key, or a disabled GitHub connection) shows at once. While any server is enabled, the tab rereads this status every 15 seconds; that is a local read.

## API

- `GET /api/github/octobot`: configured servers with their status, `serviceAgent` (whether the service has `SSH_AUTH_SOCK`), `agentSockets` (agent sockets found on the server) and `defaultPollMinutes`.
- `PUT /api/github/octobot` with `{"servers":[{"endpoint","host","login","enabled","agentSocket"?,"pollMinutes"?}]}`: replaces the list (at most 10) and restarts affected streams.
- `POST /api/github/octobot/reconnect` with `{"endpoint","login"}`: restarts that enabled server's stream now.
- `POST /api/github/octobot/key` with `{"endpoint","login","key","passphrase"?}` stores the server's SSH key (secrets must be unlocked: `423` otherwise; a wrong passphrase is `403`); `DELETE` with `{"endpoint","login"}` removes it. Server listings carry `storedKey` (the fingerprint) and `keyHeld`, plus `secretsLocked`.
- `GET /api/github/pulls` marks hosts with a connected stream as `live`, and lists enabled servers that are not delivering hints under `octobot` (after the grace period).

The client is octobot's `octobot_events` crate, vendored under `vendor/octobot-events-0.1.0`; see [its provenance](../vendor/OCTOBOT-EVENTS-SOURCES.md).
