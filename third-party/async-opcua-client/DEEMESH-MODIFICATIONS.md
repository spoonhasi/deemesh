# Modifications by deemesh

This directory is async-opcua-client 0.18.0 (https://crates.io/crates/async-opcua-client, part of
https://github.com/freeopcua/async-opcua), licensed under the Mozilla Public License 2.0 (see `LICENSE`).
deemesh-sdk and deemesh-hub are built with this modified copy.

## Change (2026-10-16)

`src/transport/state.rs`, in `end_issue_or_renew_secure_channel`: the lifetime of an issued or renewed secure
channel token is counted from the moment the response arrived, on this machine's clock, instead of from the
creation time the server reported. When the server's clock was ahead of the client's by more than half the token
lifetime, the original code never renewed the token, and the server closed the channel when the token expired.
The changed lines are marked with the comment "deemesh modification".

## Change (2026-11-08)

`src/transport/channel.rs` and `src/session/services/session.rs`: ActivateSession signs and encrypts the user
token for the server nonce of the session, kept from the last CreateSession or ActivateSession response
(`AsyncSecureChannel::session_nonce`, `update_from_activated_session`). The original code read the secure
channel's remote nonce, which every OpenSecureChannel response overwrites in Sign and SignAndEncrypt modes and
which ActivateSession responses never updated. After a lost connection the client therefore could not activate
the existing session on the reopened channel and created a new session on every reconnect, leaving the old one
on the server until it expired. The changed lines are marked with the comment "deemesh modification (2026-11-08)".

## Change (2026-12-02)

`src/session/connect.rs`, in `connect_and_activate`: when session activation fails for any reason other than a
timeout or a lost connection (a rejected login, for example) and a session id is known, the client sends
CloseSession for that session on the same channel (waiting at most 2 seconds) before it closes the channel, and
forgets the session id when the server confirms. The original code closed the channel at once, which left the
created session on the server until it expired there, so a client that kept retrying with refused credentials
could fill the server's session table. Nothing is sent when the activation failed with a timeout or a lost
connection. The changed lines are marked with the comment "deemesh modification (2026-12-02)".

## Change (2026-12-03)

Two changes that let an application abandon a connection that is still being established without leaving a
session on the server. The changed lines are marked with the comment "deemesh modification (2026-12-03)".

1. `src/session/services/session.rs`, in `Session::create_session`: the client waits 5 seconds longer for the
   response to CreateSession than the session's request timeout (`SESSION_SETUP_EXTRA_WAIT`). With the original
   code, a CreateSession response that arrived after the request timeout left a session on the server whose id
   the client never learned, so the client could not close it. ActivateSession keeps the request timeout.
2. A new method `Session::give_up_connecting` (`src/session/mod.rs`, field `connect_given_up`). After it is
   called, the session event loop starts no further connection attempt (`src/session/event_loop.rs`, the
   `Connecting` state). The attempt in progress stops opening its channel and does not send CreateSession
   (`src/session/connect.rs`, `connect_and_activate` and `ensure_and_activate_session`; a CreateSession that
   was already sent is still waited for), and it does not activate a session it has created: in
   `src/session/connect.rs`, `ensure_and_activate_session` returns before ActivateSession or abandons one in
   flight, and `connect_and_activate` then sends CloseSession for the known session id before it closes the
   channel (the same code path as the change of 2026-12-02; it now also runs when the attempt was given up and
   ended with a timeout). The original code offered no way to stop the retries of a connection that had never
   been established (`disable_reconnects` applies only after an established connection is lost), so an
   application that stopped waiting could only drop the session object, and whatever the attempts created
   stayed on the server until it expired there.

No other file of the crate was changed. `LICENSE` and this file were added.
