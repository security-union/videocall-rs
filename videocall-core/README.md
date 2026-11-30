# videocall-core

This crate is the brain of a [videocall.rs](https://github.com/security-union/videocall-rs)
client. You bring the sockets, the camera and the screen, and it tells you what to do next.

So if you are writing a client (a robot, a bot, a native app, a terminal UI), you don't
have to work out again when to reconnect, which relay to pick, or what to do when the mic
somebody just selected fails to open. You tell the crate what happened and it hands you
back a list of things to do. The terminal client, `videocall-cli meeting join`, is the
first client that drives it.

## How you use it

There is one function. You give it the current state and an event, and you get back the
next state and a list of effects:

```rust
let next = step(Variant::Fixed, &state, &Event::Ui(UiCommand::SetMicrophone(true)));
// next.effects has Effect::StartMicrophone { start: 1, device: None }
```

An event is something that happened: a key was pressed, a connection opened, a packet
arrived, a timer fired. An effect is something for you to do: open this connection, send
this packet, start the microphone, arm that timer. The crate never touches the network or
a device, that half is yours.

Here is what it takes care of:

- joining a meeting and sitting in the waiting room
- picking a relay over WebTransport or WebSocket, and switching when a better one shows up
- reconnecting with backoff, and knowing when to give up
- who is in the call
- when to ask a sender for a keyframe
- mic, camera and switching devices mid-call
- host actions, like admitting somebody

## Why you can trust it

Every decision has a rule behind it, and a rule is just a sentence. Here is one:

> 38. with more than one live candidate, a connection without an RTT sample is never elected

The tests use [Correcto](https://github.com/security-union/correcto) to walk every order
the events can arrive in, on a network that delays, drops and reorders packets. If a rule
can break, you get the shortest sequence of events that breaks it.

I also wanted to know the checker is really looking, so the crate keeps 27 buggy versions
of the client and every one of them has to get caught. You can run all of it:

```bash
cargo test -p videocall-core
```

## Where things are

- `model`: the state, the events, the effects and `step`.
- `classify`: turns a packet from the relay into an event.
- `rules`: all the rules, in [`src/rules.rs`](src/rules.rs).
- `view`: what a screen needs to show, ready to subscribe to.
- `check`: the hostile network and the scenarios the tests explore.

## What it doesn't cover

The checks are about the decisions. Sockets, codecs and audio live in your client, and
those need their own tests.

Any rule you think is missing? I would love to hear it, open an issue.
