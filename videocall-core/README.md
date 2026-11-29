# videocall-core

The control logic of a [videocall.rs](https://github.com/security-union/videocall-rs) client,
written as one pure function and checked against every order events can arrive in.

So the function is `step(state, event)`, and it returns the next state and a list of effects.
It does no I/O and it has no clock and no randomness. A driver feeds it events (a packet
arrived, a timer fired, somebody pressed mute) and performs the effects it gets back (open
this connection, arm that timer, ask for a keyframe).

What it decides: joining and the waiting room, relay election over WebTransport and
WebSocket, re-election, reconnect with backoff and when to give up, the roster, keyframe
requests, mic, camera and device switching, and host actions.

## The rules

A rule is a sentence about every state the client can reach. Here is one:

> 38. with more than one live candidate, a connection without an RTT sample is never elected

[Correcto](https://github.com/security-union/correcto) explores the client against an
environment that delays, drops and reorders, and when a rule breaks it hands back the
shortest sequence of events that breaks it. All of them are in [`src/rules.rs`](src/rules.rs).

I also wanted to know the checker is really looking, so the crate keeps 27 buggy clients
and each one has to get caught. This one elects a relay it never heard from:

```rust
let scenario = configurations::two_relay_election();
let report = explore::<BuggyElectsSilentCandidate>(&scenario);
caught(
    "buggy: elects a silent candidate",
    &report,
    rules::SILENT_NEVER_WINS,
);
```

That is cut from [`tests/exploration.rs`](tests/exploration.rs). You can run all of it:

```bash
cargo test -p videocall-core
```

## Where things are

- `model`: `ClientState`, `Event`, `Effect` and `step`.
- `classify`: turns an inbound packet into a model event, so the model never sees protobuf.
- `rules`: the rules, as sentences and as checker properties.
- `view`: what a screen shows, as slots that notify on change.
- `check`: the hostile environment and the configurations the tests explore.

The object the checker explores, `model::CallClient`, is the same one the driver runs.

## What it doesn't cover

The proof is about the model, inside the budgets each configuration sets. Sockets, codecs
and audio live in the driver, and those are tested the usual way.

Any rule you think is missing? I would love to hear it, open an issue.
