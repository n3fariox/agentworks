# Octobot event stream client

`octobot-events-0.1.0` is a source copy of the `events` crate (`octobot_events`) from [tanium/octobot](https://github.com/tanium/octobot) at commit `d788d974176e4e1a2e9d08f017c8e6601bc0d781` ("feat: Stream change hints to octobot users over gRPC (#481)"). It is not published to crates.io. It holds the event stream's protocol (`proto/octobot/events/v1/events.proto`) and the reconnecting, SSH-signing client that [octobot event streams](../docs/GITHUB-OCTOBOT.md) use.

MIT licensed; `LICENSE.txt` is copied from the repository root.

The sources are unchanged. The only packaging change is an empty `[workspace]` at the end of `Cargo.toml`, so the crate builds as its own workspace, as the other vendored crates do. The build script compiles the proto with `protox`, so no `protoc` is needed.

To update: copy `events/` and `LICENSE.txt` from the new octobot commit, keep the `[workspace]` line, record the commit here, and run the octobot tests (`cargo test -p agentworks --bin agentworks octobot`). The server and client must agree on the proto and on `signed_message`/`signed_authority`, so check octobot's changelog for protocol changes.
