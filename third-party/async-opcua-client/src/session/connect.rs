use std::sync::Arc;

use tokio::{pin, select};
use tracing::info;

use crate::transport::{Connector, SecureChannelEventLoop, TransportPollResult};
use opcua_types::{NodeId, StatusCode};

use super::Session;

/// This struct manages the task of connecting to the server.
/// It will only make a single attempt, so whatever is calling it is responsible for retries.
pub(super) struct SessionConnector {
    inner: Arc<Session>,
}

/// When the session connects to the server, this describes
/// how that happened, whether a new session was created, or an old session was reactivated.
#[derive(Debug, Clone)]
pub enum SessionConnectMode {
    /// A new session was created with session ID given by the inner [`NodeId`]
    NewSession(NodeId),
    /// An old session was reactivated with session ID given by the inner [`NodeId`]
    ReactivatedSession(NodeId),
}

/// deemesh modification (2026-12-02): how long the CloseSession sent after a refused ActivateSession may take.
const REFUSED_SESSION_CLOSE_LIMIT: std::time::Duration = std::time::Duration::from_secs(2);

/// deemesh modification (2026-12-02): whether a failed session activation is the server's refusal, as opposed
/// to a timeout or a lost connection (after which the channel cannot be used to close the session).
fn refused_by_server(status: StatusCode) -> bool {
    !matches!(
        status,
        StatusCode::BadTimeout
            | StatusCode::BadRequestTimeout
            | StatusCode::BadConnectionClosed
            | StatusCode::BadCommunicationError
            | StatusCode::BadSecureChannelClosed
            | StatusCode::BadNotConnected
            | StatusCode::BadServerNotConnected
            | StatusCode::BadDisconnect
            | StatusCode::BadConnectionRejected
    )
}

impl SessionConnector {
    pub(super) fn new(session: Arc<Session>) -> Self {
        Self { inner: session }
    }

    pub(super) async fn try_connect<T: Connector>(
        &self,
        connector: &T,
    ) -> Result<(SecureChannelEventLoop<T::Transport>, SessionConnectMode), StatusCode> {
        self.connect_and_activate(connector).await
    }

    async fn connect_and_activate<T: Connector>(
        &self,
        connector: &T,
    ) -> Result<(SecureChannelEventLoop<T::Transport>, SessionConnectMode), StatusCode> {
        // deemesh modification (2026-12-03): once the application has given up on this connection
        // (`Session::give_up_connecting`), stop opening the channel. Before, the channel was opened to its
        // end and CreateSession was then sent on it, which created a session nobody was going to use.
        let given_up = &self.inner.connect_given_up;
        if given_up.is_cancelled() {
            return Err(StatusCode::BadRequestCancelledByClient);
        }
        let mut event_loop = tokio::select! {
            r = self.inner.channel.connect_no_retry(connector) => r?,
            _ = given_up.cancelled() => return Err(StatusCode::BadRequestCancelledByClient),
        };

        let activate_fut = self.ensure_and_activate_session();
        pin!(activate_fut);

        let res = loop {
            select! {
                r = event_loop.poll() => {
                    if let TransportPollResult::Closed(c) = r {
                        return Err(c);
                    }
                },
                r = &mut activate_fut => break r,
            }
        };

        let id = match res {
            Ok(id) => id,
            Err(e) => {
                // deemesh modification (2026-12-02): when the server refused to activate a session it had
                // just created (a rejected login, for example), close that session on this channel before
                // the channel is closed. The original code closed the channel right away, which left the
                // session on the server until it expired there; a client that retried with the same
                // credentials every few seconds filled the server's session table. Not done when the
                // failure is a timeout or a lost connection: the channel cannot carry the request then,
                // and the session is kept so that the next attempt can activate it.
                // deemesh modification (2026-12-03): the same when the application gave up on this
                // connection while the session was being set up (`Session::give_up_connecting`) and
                // the attempt ended for that reason or with a timeout: the session id is known, the
                // channel may still carry the request, and nobody will use the session.
                let mut closed = false;
                let given_up = self.inner.connect_given_up.is_cancelled()
                    && matches!(
                        e,
                        StatusCode::BadRequestCancelledByClient
                            | StatusCode::BadTimeout
                            | StatusCode::BadRequestTimeout
                    );
                if (refused_by_server(e) || given_up) && !self.inner.session_id.load().is_null() {
                    let close_fut = self.inner.close_session(true);
                    pin!(close_fut);
                    let limit = tokio::time::sleep(REFUSED_SESSION_CLOSE_LIMIT);
                    pin!(limit);
                    loop {
                        select! {
                            r = event_loop.poll() => {
                                if let TransportPollResult::Closed(_) = r {
                                    closed = true;
                                    break;
                                }
                            },
                            r = &mut close_fut => {
                                if r.is_ok() {
                                    // The session is gone on the server: the next attempt creates a new one.
                                    self.inner.reset();
                                }
                                break;
                            },
                            _ = &mut limit => break,
                        }
                    }
                }

                if !closed {
                    self.inner.channel.close_channel().await;

                    loop {
                        if matches!(event_loop.poll().await, TransportPollResult::Closed(_)) {
                            break;
                        }
                    }
                }

                return Err(e);
            }
        };

        Ok((event_loop, id))
    }

    async fn ensure_and_activate_session(&self) -> Result<SessionConnectMode, StatusCode> {
        let should_create_session = self.inner.session_id.load().is_null();

        if should_create_session {
            // deemesh modification (2026-12-03): do not send CreateSession after the application gave up.
            // A CreateSession that is already on its way is still waited for, so that the session it
            // creates can be closed.
            if self.inner.connect_given_up.is_cancelled() {
                return Err(StatusCode::BadRequestCancelledByClient);
            }
            self.inner.create_session().await?;
        }

        // deemesh modification (2026-12-03): the application gave up on this connection. Do not activate
        // the session; the caller closes it (its id is known now) before closing the channel. An
        // activation in flight is abandoned the same way: waiting for its answer would only delay the
        // close, and the server handles the two requests in the order they were sent.
        let given_up = &self.inner.connect_given_up;
        if given_up.is_cancelled() {
            return Err(StatusCode::BadRequestCancelledByClient);
        }
        let activated = tokio::select! {
            r = self.inner.activate_session() => r,
            _ = given_up.cancelled() => Err(StatusCode::BadRequestCancelledByClient),
        };
        if given_up.is_cancelled() && activated.is_err() {
            return Err(StatusCode::BadRequestCancelledByClient);
        }

        let reconnect = match activated {
            Err(status_code) if !should_create_session => {
                info!(
                    "Session activation failed on reconnect, error = {}, creating a new session",
                    status_code
                );
                self.inner.reset();
                let id = self.inner.create_session().await?;
                self.inner.activate_session().await?;
                SessionConnectMode::NewSession(id)
            }
            Err(e) => return Err(e),
            Ok(_) => {
                let session_id = (**self.inner.session_id.load()).clone();
                if should_create_session {
                    SessionConnectMode::NewSession(session_id)
                } else {
                    SessionConnectMode::ReactivatedSession(session_id)
                }
            }
        };

        if self.inner.recreate_subscriptions {
            self.inner.transfer_subscriptions_from_old_session().await;
        }

        Ok(reconnect)
    }
}
